//! Sound on macOS: the system's output captured through ScreenCaptureKit (macOS 13 on; this
//! program's own sound left out), and playback through an Audio Queue.
//!
//! macOS may end a sound stream, for example because the display it was opened for is gone. One
//! that works delivers all the time, silence too: when nothing comes any more, a new one is
//! opened.

#![cfg_attr(test, allow(dead_code))] // tests play through a fake player (`crate::audio`)

use super::capture::{CMTime, ask, displays, sc_display, screen_recording_allowed, shareable_content};
use super::objc::{self, Id, NIL, Obj, Sel};
use crate::log;
use crate::msg;
use crate::platform::jitter::JitterBuffer;
use crate::util::{Error, Result};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

type OnPcm = Box<dyn FnMut(&[i16], u32, u8) + Send>;

const RATE: u32 = 48_000;
const CHANNELS: u8 = 2;
/// Audio handed on per call, as on the other platforms.
const CHUNK_FRAMES: usize = RATE as usize / 50;
const SC_STREAM_OUTPUT_TYPE_AUDIO: isize = 1;
/// How often to look whether sound still comes. Between tries to open a new stream it is longer
/// each time, up to `RETRY_MAX`.
const CHECK: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(8);

const K_AUDIO_FORMAT_LINEAR_PCM: u32 = 0x6c70_636d; // 'lpcm'
const FLAG_IS_FLOAT: u32 = 1;
const FLAG_IS_SIGNED_INTEGER: u32 = 1 << 2;
const FLAG_IS_PACKED: u32 = 1 << 3;
const FLAG_IS_NON_INTERLEAVED: u32 = 1 << 5;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Asbd {
    sample_rate: f64,
    format_id: u32,
    format_flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels_per_frame: u32,
    bits_per_channel: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AudioBuffer {
    channels: u32,
    size: u32,
    data: *mut c_void,
}

/// An AudioBufferList with room for two buffers (stereo, non-interleaved).
#[repr(C)]
struct BufferList {
    count: u32,
    buffers: [AudioBuffer; 2],
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    fn CMSampleBufferGetFormatDescription(sb: *const c_void) -> *const c_void;
    fn CMAudioFormatDescriptionGetStreamBasicDescription(desc: *const c_void) -> *const Asbd;
    fn CMSampleBufferGetNumSamples(sb: *const c_void) -> isize;
    #[allow(clippy::too_many_arguments)]
    fn CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sb: *const c_void,
        size_needed: *mut usize,
        list: *mut BufferList,
        list_size: usize,
        alloc: *const c_void,
        block_alloc: *const c_void,
        flags: u32,
        block: *mut *const c_void,
    ) -> i32;
}

// --- Capture

struct CaptureShared {
    on_pcm: Mutex<OnPcm>,
    /// Interleaved samples waiting to make a whole chunk.
    pending: Mutex<Vec<i16>>,
    /// Something came since this was last cleared.
    heard: AtomicBool,
}

fn sink_class() -> objc::Class {
    static ONCE: Once = Once::new();
    static mut CLASS: usize = 0;
    ONCE.call_once(|| unsafe {
        let cls = objc::objc_allocateClassPair(objc::class(c"NSObject"), c"SafeRdpAudioSink".as_ptr(), 0);
        assert!(!cls.is_null(), "SafeRdpAudioSink exists already");
        objc::class_addIvar(cls, c"shared".as_ptr(), size_of::<usize>(), 3, c"^v".as_ptr());
        objc::class_addMethod(cls, objc::sel(c"stream:didOutputSampleBuffer:ofType:"), on_audio as *const c_void, c"v@:@^{opaqueCMSampleBuffer=}q".as_ptr());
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
    unsafe { CLASS as objc::Class }
}

fn slot(this: Id) -> *mut *const CaptureShared {
    unsafe {
        let ivar = objc::class_getInstanceVariable(objc::object_getClass(this), c"shared".as_ptr());
        this.cast::<u8>().offset(objc::ivar_getOffset(ivar)).cast()
    }
}

fn shared_of<'a>(this: Id) -> Option<&'a CaptureShared> {
    let p = unsafe { *slot(this) };
    (!p.is_null()).then(|| unsafe { &*p })
}

/// One sample of any of the formats ScreenCaptureKit hands out, as 16-bit.
fn sample(data: *const u8, index: usize, float: bool, bits: u32) -> i16 {
    unsafe {
        if float && bits == 32 {
            let v = data.cast::<f32>().add(index).read_unaligned();
            (v.clamp(-1.0, 1.0) * 32767.0).round() as i16
        } else if !float && bits == 16 {
            data.cast::<i16>().add(index).read_unaligned()
        } else if !float && bits == 32 {
            (data.cast::<i32>().add(index).read_unaligned() >> 16) as i16
        } else {
            0
        }
    }
}

extern "C" fn on_audio(this: Id, _cmd: Sel, _stream: Id, sb: *const c_void, kind: isize) {
    if kind != SC_STREAM_OUTPUT_TYPE_AUDIO || sb.is_null() {
        return;
    }
    let Some(shared) = shared_of(this) else { return };
    unsafe {
        let desc = CMSampleBufferGetFormatDescription(sb);
        let asbd = if desc.is_null() { std::ptr::null() } else { CMAudioFormatDescriptionGetStreamBasicDescription(desc) };
        if asbd.is_null() || (*asbd).format_id != K_AUDIO_FORMAT_LINEAR_PCM {
            return;
        }
        let a = *asbd;
        let frames = CMSampleBufferGetNumSamples(sb).max(0) as usize;
        let channels = (a.channels_per_frame as usize).clamp(1, 2);
        let float = a.format_flags & FLAG_IS_FLOAT != 0;
        let planar = a.format_flags & FLAG_IS_NON_INTERLEAVED != 0;
        let mut list = BufferList { count: 0, buffers: [AudioBuffer { channels: 0, size: 0, data: std::ptr::null_mut() }; 2] };
        let mut block: *const c_void = std::ptr::null();
        if CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(sb, std::ptr::null_mut(), &mut list, size_of::<BufferList>(), std::ptr::null(), std::ptr::null(), 1, &mut block) != 0 {
            return;
        }
        shared.heard.store(true, Ordering::SeqCst);
        let bytes = (a.bits_per_channel / 8).max(1) as usize;
        let mut pending = shared.pending.lock().unwrap_or_else(PoisonError::into_inner);
        for f in 0..frames {
            for ch in 0..CHANNELS as usize {
                let c = ch.min(channels - 1);
                let v = if planar {
                    let b = list.buffers[c.min(list.count.saturating_sub(1) as usize)];
                    if b.data.is_null() || (f + 1) * bytes > b.size as usize { 0 } else { sample(b.data.cast(), f, float, a.bits_per_channel) }
                } else {
                    let b = list.buffers[0];
                    let i = f * channels + c;
                    if b.data.is_null() || (i + 1) * bytes > b.size as usize { 0 } else { sample(b.data.cast(), i, float, a.bits_per_channel) }
                };
                pending.push(v);
            }
        }
        if !block.is_null() {
            super::cf::CFRelease(block);
        }
        let chunk = CHUNK_FRAMES * CHANNELS as usize;
        if pending.len() >= chunk {
            let mut on_pcm = shared.on_pcm.lock().unwrap_or_else(PoisonError::into_inner);
            let whole = pending.len() - pending.len() % chunk;
            for c in pending[..whole].chunks(chunk) {
                on_pcm(c, RATE, CHANNELS);
            }
            pending.drain(..whole);
        }
    }
}

/// Only says why: that nothing comes any more is noticed anyway (`watch`).
extern "C" fn on_stop(_this: Id, _cmd: Sel, _stream: Id, error: Id) {
    log!("sound capture stopped: {}", unsafe { objc::ns_error(error) });
}

extern "C" fn sink_dealloc(this: Id, _cmd: Sel) {
    unsafe {
        let p = std::ptr::replace(slot(this), std::ptr::null());
        if !p.is_null() {
            drop(Arc::from_raw(p));
        }
        #[repr(C)]
        struct Super {
            receiver: Id,
            class: objc::Class,
        }
        let sup = Super { receiver: this, class: objc::class(c"NSObject") };
        let f: unsafe extern "C" fn(*const Super, Sel) = std::mem::transmute(objc::objc_msgSendSuper as *const ());
        f(&sup, objc::sel(c"dealloc"));
    }
}

/// One of ScreenCaptureKit's streams, running.
struct Stream {
    stream: Obj,
    _sink: Obj,
    queue: *mut c_void,
}

unsafe impl Send for Stream {}

impl Stream {
    fn open(shared: &Arc<CaptureShared>) -> Result<Stream> {
        let _pool = objc::Pool::new();
        let display = displays().into_iter().next().ok_or("no display")?;
        let content = shareable_content()?;
        let sc = sc_display(&content, display.id)?;
        unsafe {
            let empty = msg!(objc::class(c"NSArray"), c"array" => Id);
            let filter = msg!(objc::class(c"SCContentFilter"), c"alloc" => Id);
            let filter = Obj::own(msg!(filter, c"initWithDisplay:excludingWindows:", sc; Id, empty; Id => Id)).ok_or("SCContentFilter")?;
            let config = Obj::own(msg!(objc::class(c"SCStreamConfiguration"), c"new" => Id)).ok_or("SCStreamConfiguration")?;
            let c = config.get();
            if msg!(c, c"respondsToSelector:", objc::sel(c"setCapturesAudio:"); Sel => i8) == 0 {
                return Err(Error::msg("sound capture needs macOS 13 or later"));
            }
            msg!(c, c"setCapturesAudio:", 1i8; i8 => ());
            msg!(c, c"setExcludesCurrentProcessAudio:", 1i8; i8 => ());
            msg!(c, c"setSampleRate:", RATE as isize; isize => ());
            msg!(c, c"setChannelCount:", CHANNELS as isize; isize => ());
            // The pictures this stream makes are not used: as few and small as can be.
            msg!(c, c"setWidth:", 2usize; usize => ());
            msg!(c, c"setHeight:", 2usize; usize => ());
            msg!(c, c"setMinimumFrameInterval:", CMTime::new(10, 1); CMTime => ());

            let sink = Obj::own(msg!(sink_class(), c"new" => Id)).ok_or("audio sink")?;
            *slot(sink.get()) = Arc::into_raw(shared.clone());
            let stream = msg!(objc::class(c"SCStream"), c"alloc" => Id);
            let stream = Obj::own(msg!(stream, c"initWithFilter:configuration:delegate:", filter.get(); Id, c; Id, sink.get(); Id => Id)).ok_or("SCStream")?;
            let queue = objc::stream_queue(c"safe-rdp.audio");
            let mut err: Id = NIL;
            let added = msg!(stream.get(), c"addStreamOutput:type:sampleHandlerQueue:error:",
                sink.get(); Id, SC_STREAM_OUTPUT_TYPE_AUDIO; isize, queue; *mut c_void, &mut err; *mut Id => i8);
            if added == 0 {
                objc::dispatch_release(queue);
                return Err(Error::msg(format!("adding the sound output: {}", objc::ns_error(err))));
            }
            let s = Stream { stream, _sink: sink, queue };
            ask("starting the sound capture", false, |h| msg!(s.stream.get(), c"startCaptureWithCompletionHandler:", h; *const c_void => ()))?;
            Ok(s)
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let _pool = objc::Pool::new();
        let stream = self.stream.get();
        let _ = ask("stopping the sound capture", false, |h| unsafe { msg!(stream, c"stopCaptureWithCompletionHandler:", h; *const c_void => ()) });
        unsafe { objc::dispatch_release(self.queue) };
    }
}

/// The system's sound, captured until this is dropped.
pub struct AudioCapture {
    /// Dropped to end the thread.
    end: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl AudioCapture {
    /// ScreenCaptureKit's sound comes with the screen recording permission.
    pub fn available() -> bool {
        screen_recording_allowed(false)
    }

    /// `on_pcm(samples, rate, channels)` receives interleaved 16-bit PCM (48 kHz stereo) in 20 ms
    /// chunks, from ScreenCaptureKit's queue. Fails when there is no sound to be had now; what
    /// goes wrong later is mended.
    pub fn start(on_pcm: OnPcm) -> Result<AudioCapture> {
        let shared = Arc::new(CaptureShared { on_pcm: Mutex::new(on_pcm), pending: Mutex::new(Vec::new()), heard: AtomicBool::new(false) });
        let stream = Stream::open(&shared)?;
        let (end, ended) = mpsc::channel();
        let thread = std::thread::Builder::new().name("audio-capture".into()).spawn(move || watch(stream, &shared, &ended))?;
        Ok(AudioCapture { end: Some(end), thread: Some(thread) })
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.end = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Keeps a stream open until the other end of `ended` is dropped.
fn watch(stream: Stream, shared: &Arc<CaptureShared>, ended: &mpsc::Receiver<()>) {
    let mut stream = Some(stream);
    let mut wait = CHECK;
    while ended.recv_timeout(wait) == Err(mpsc::RecvTimeoutError::Timeout) {
        if shared.heard.swap(false, Ordering::SeqCst) {
            if wait != CHECK {
                log!("sound capture resumed");
            }
            wait = CHECK;
            continue;
        }
        if wait == CHECK {
            log!("no sound comes from macOS any more; starting its capture again");
        }
        // The old stream is gone before the new one begins: their samples do not mix.
        drop(stream.take());
        stream = Stream::open(shared).ok();
        wait = (wait * 2).min(RETRY_MAX);
    }
}

// --- Playback

type AudioQueueRef = *mut c_void;

#[repr(C)]
struct QueueBuffer {
    capacity: u32,
    data: *mut c_void,
    size: u32,
    user: *mut c_void,
    packet_capacity: u32,
    packets: *mut c_void,
    packet_count: u32,
}

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioQueueNewOutput(
        format: *const Asbd,
        callback: extern "C" fn(*mut c_void, AudioQueueRef, *mut QueueBuffer),
        user: *mut c_void,
        run_loop: *const c_void,
        mode: *const c_void,
        flags: u32,
        out: *mut AudioQueueRef,
    ) -> i32;
    fn AudioQueueAllocateBuffer(q: AudioQueueRef, size: u32, out: *mut *mut QueueBuffer) -> i32;
    fn AudioQueueEnqueueBuffer(q: AudioQueueRef, b: *mut QueueBuffer, n: u32, desc: *const c_void) -> i32;
    fn AudioQueueStart(q: AudioQueueRef, at: *const c_void) -> i32;
    fn AudioQueueStop(q: AudioQueueRef, immediate: u8) -> i32;
    fn AudioQueueDispose(q: AudioQueueRef, immediate: u8) -> i32;
}

/// Jitter buffer: start at 40 ms queued, cap at 300 ms, as on Linux; the queue's buffers add 30 ms.
const START_MS: u32 = 40;
const MAX_MS: u32 = 300;
const BUFFER_MS: u32 = 10;
const BUFFERS: usize = 3;

struct PlayShared {
    buf: Mutex<JitterBuffer>,
    stopping: AtomicBool,
}

extern "C" fn refill(user: *mut c_void, q: AudioQueueRef, b: *mut QueueBuffer) {
    let shared = unsafe { &*user.cast::<PlayShared>() };
    if shared.stopping.load(Ordering::SeqCst) {
        return;
    }
    unsafe {
        let b = &mut *b;
        let n = b.capacity as usize / 2;
        let out = std::slice::from_raw_parts_mut(b.data.cast::<i16>(), n);
        shared.buf.lock().unwrap_or_else(PoisonError::into_inner).pull(out);
        b.size = (n * 2) as u32;
        AudioQueueEnqueueBuffer(q, b, 0, std::ptr::null());
    }
}

pub struct AudioPlayer {
    queue: AudioQueueRef,
    shared: *const PlayShared,
}

unsafe impl Send for AudioPlayer {}

impl AudioPlayer {
    /// Plays `rate` Hz, 1 or 2 channel 16-bit PCM.
    pub fn new(rate: u32, channels: u8) -> Result<AudioPlayer> {
        if !(8_000..=384_000).contains(&rate) || !(1..=2).contains(&channels) {
            return Err(Error::msg(format!("unsupported playback format: {rate} Hz, {channels} channels")));
        }
        let format = Asbd {
            sample_rate: rate as f64,
            format_id: K_AUDIO_FORMAT_LINEAR_PCM,
            format_flags: FLAG_IS_SIGNED_INTEGER | FLAG_IS_PACKED,
            bytes_per_packet: 2 * channels as u32,
            frames_per_packet: 1,
            bytes_per_frame: 2 * channels as u32,
            channels_per_frame: channels as u32,
            bits_per_channel: 16,
            reserved: 0,
        };
        let shared = Box::into_raw(Box::new(PlayShared {
            buf: Mutex::new(JitterBuffer::new(rate, channels, START_MS, MAX_MS)),
            stopping: AtomicBool::new(false),
        }));
        let mut q: AudioQueueRef = std::ptr::null_mut();
        let st = unsafe { AudioQueueNewOutput(&format, refill, shared.cast(), std::ptr::null(), std::ptr::null(), 0, &mut q) };
        if st != 0 {
            drop(unsafe { Box::from_raw(shared) });
            return Err(Error::msg(format!("cannot open sound output (AudioQueue error {st})")));
        }
        let player = AudioPlayer { queue: q, shared };
        let bytes = (rate * BUFFER_MS / 1000) * 2 * channels as u32;
        for _ in 0..BUFFERS {
            let mut b: *mut QueueBuffer = std::ptr::null_mut();
            if unsafe { AudioQueueAllocateBuffer(q, bytes, &mut b) } != 0 || b.is_null() {
                return Err(Error::msg("cannot allocate sound buffers"));
            }
            refill(shared.cast(), q, b);
        }
        let st = unsafe { AudioQueueStart(q, std::ptr::null()) };
        if st != 0 {
            return Err(Error::msg(format!("cannot start sound output (AudioQueue error {st})")));
        }
        Ok(player)
    }

    /// Queues interleaved 16-bit PCM.
    pub fn push(&mut self, pcm: &[i16]) {
        unsafe { &*self.shared }.buf.lock().unwrap_or_else(PoisonError::into_inner).push(pcm);
    }
}

impl Drop for AudioPlayer {
    fn drop(&mut self) {
        unsafe {
            (*self.shared).stopping.store(true, Ordering::SeqCst);
            AudioQueueStop(self.queue, 1);
            // Disposing waits for the callback thread: nothing uses `shared` after it.
            AudioQueueDispose(self.queue, 1);
            drop(Box::from_raw(self.shared.cast_mut()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "needs a sound output; run on a Mac with --ignored"]
    fn plays_silence() {
        let mut p = AudioPlayer::new(48_000, 2).unwrap();
        for _ in 0..10 {
            p.push(&[0i16; 960 * 2]);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        drop(p);
        // A second one after the first is gone.
        AudioPlayer::new(44_100, 1).unwrap().push(&[0i16; 441]);
    }
}
