//! The viewer's session, shared by the Linux (X11) and macOS (AppKit) windows: connecting and
//! reconnecting, reading the host's messages into the framebuffer, files both ways, sound, and
//! what the window shows besides the picture. The windows draw, take input and call `control`.

use super::keymap::{KEY_END, KEY_ENTER, KEY_KPENTER};
use super::mem::LockedBuf;
use crate::audio::AudioReceiver;
use crate::channel::RecordReader;
use crate::codec::{self, Rect};
use crate::files;
use crate::log;
use crate::platform::clipboard::Clipboard;
use crate::proto::*;
use crate::util::{Error, Result, Secret};
use crate::viewer::{self as core, Connection, EndKind, FrameLock, Next, OutQueue, ResizePacer, TileDecoder, ViewerOptions};
use std::collections::{HashMap, VecDeque};
use std::net::{Shutdown, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Wakes the window's event loop: something it shows changed, or the session ended.
pub(crate) trait Wakeup: Send + Sync {
    fn wake(&self);
}

/// Largest remote screen accepted (two 8K screens side by side), bounding what a host can make
/// the viewer allocate.
pub(crate) const MAX_PIXELS: usize = 2 * 7680 * 4320;
pub(crate) const MAX_DOWNLOADS: usize = 8;
/// How long a short message stays in the title and over the picture.
pub(crate) const TOAST: Duration = Duration::from_secs(4);

/// How long closing the window waits for the session thread: one in the middle of a reconnect
/// attempt may take its handshake's time, and the process ends anyway.
pub(crate) const CLOSE_WAIT: Duration = Duration::from_secs(2);
/// Most files one drop sends, and most waiting to be sent (as in the Windows viewer).
pub(crate) const MAX_BATCH: usize = 1000;
/// How long a drop waits for Enter.
pub(crate) const ASK_FOR: Duration = Duration::from_secs(60);


// evdev codes of the hotkeys besides those in `keymap`.
pub(crate) const KEY_1: u16 = 2;
pub(crate) const KEY_9: u16 = 10;
pub(crate) const KEY_0: u16 = 11;
pub(crate) const KEY_Q: u16 = 16;
pub(crate) const KEY_P: u16 = 25;
pub(crate) const KEY_S: u16 = 31;
pub(crate) const KEY_B: u16 = 48;

/// What a Ctrl+Alt hotkey does.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Hotkey {
    FullScreen,
    Sas,
    /// A zero-based monitor index, or `MONITOR_ALL`.
    Monitor(u8),
    GetFiles,
    Sound,
    Quality,
    Privacy,
}

/// The hotkey Ctrl+Alt+`evdev` is, if any.
pub(crate) fn hotkey(evdev: u16) -> Option<Hotkey> {
    Some(match evdev {
        KEY_ENTER | KEY_KPENTER => Hotkey::FullScreen,
        KEY_END => Hotkey::Sas,
        KEY_1..=KEY_9 => Hotkey::Monitor((evdev - KEY_1) as u8),
        KEY_0 => Hotkey::Monitor(MONITOR_ALL),
        KEY_P => Hotkey::GetFiles,
        KEY_S => Hotkey::Sound,
        KEY_Q => Hotkey::Quality,
        KEY_B => Hotkey::Privacy,
        _ => return None,
    })
}

/// The hotkey a key pressed with Ctrl and Alt alone is, with a host of `monitors`: a digit only
/// for a monitor the host has, and only when it has several (otherwise it is typed there).
pub(crate) fn local_hotkey(evdev: u16, monitors: u8) -> Option<Hotkey> {
    match hotkey(evdev)? {
        Hotkey::Monitor(m) if monitors < 2 || (m != MONITOR_ALL && m >= monitors) => None,
        h => Some(h),
    }
}

/// What a drop of `paths` asks before anything is sent.
pub(crate) fn drop_question(paths: &[PathBuf], cut: bool) -> String {
    let first = paths.first().and_then(|p| p.file_name()).map(|n| printable(&n.to_string_lossy())).unwrap_or_default();
    let more = match paths.len() {
        0 | 1 => String::new(),
        n => format!(" (+{} more{})", n - 1, if cut { ", the first 1000 of those dropped" } else { "" }),
    };
    format!("send {first}{more} to the host? Enter: send, Esc: do not")
}

/// The quality after `q` (a `QUALITY_*`; the host's own choice counts as balanced, its default).
pub(crate) fn next_quality(q: u8) -> u32 {
    match q as u32 {
        QUALITY_LOSSLESS => QUALITY_BALANCED,
        QUALITY_LOW => QUALITY_LOSSLESS,
        _ => QUALITY_LOW,
    }
}

pub(crate) fn quality_name(q: u32) -> &'static str {
    match q {
        QUALITY_LOSSLESS => "lossless",
        QUALITY_LOW => "low",
        _ => "balanced",
    }
}

pub(crate) fn monitor_name(m: u8) -> String {
    if m == MONITOR_ALL { "all monitors".into() } else { format!("monitor {}", m as u32 + 1) }
}

/// What the window shows while reconnecting, after `why` the connection was lost (or the last
/// attempt failed): the host's words cut short, without control characters.
pub(crate) fn reconnect_note(why: &str) -> String {
    let why: String = printable(why).chars().take(120).collect();
    if why.is_empty() { "reconnecting...".into() } else { format!("reconnecting ({why})...") }
}

/// A setting's state as the host confirms it (`ServerMsg::State`), applied to `opts` (what the
/// next hello asks for): what to answer, and what to tell the user. Sound and the privacy
/// screen stay the user's choice, as in the other viewers: the host may confirm or end them,
/// never start them, and is not believed when it says that something nobody asked for is
/// unavailable (it could have that shown as often as it likes).
pub(crate) fn on_state(opts: &mut ViewerOptions, key: u8, value: u32) -> (Option<ClientMsg>, Option<String>) {
    match key {
        SET_AUDIO | SET_PRIVACY => {
            let (wanted, what) = if key == SET_AUDIO { (&mut opts.audio, "sound") } else { (&mut opts.privacy, "privacy mode") };
            let asked = *wanted;
            if value == STATE_UNAVAILABLE {
                *wanted = false;
                let note = if key == SET_AUDIO { "the host does not share its sound" } else { "the host does not offer privacy mode" };
                return (None, asked.then(|| note.into()));
            }
            if !asked && value != 0 {
                return (Some(ClientMsg::Set { key, value: 0 }), None);
            }
            if asked && value == 0 {
                *wanted = false;
                return (None, Some(format!("{what} off")));
            }
            (None, None)
        }
        SET_MONITOR if value <= MONITOR_ALL as u32 => {
            let shown = value as u8;
            let other = opts.monitor != MONITOR_DEFAULT && opts.monitor != shown;
            opts.monitor = shown;
            (None, other.then(|| format!("showing {}", monitor_name(shown))))
        }
        _ => (None, None),
    }
}


pub(crate) fn check_size(w: usize, h: usize) -> Result<()> {
    if w * h > MAX_PIXELS {
        crate::bail!("remote screen {w}x{h} is too large");
    }
    Ok(())
}


/// The remote screen as last decoded.
pub(crate) struct Framebuffer {
    pub(crate) w: usize,
    pub(crate) h: usize,
    pub(crate) px: LockedBuf,
    pub(crate) dirty: Option<Rect>,
    /// The remote size changed: everything must be rescaled.
    pub(crate) resized: bool,
    pub(crate) resizes: ResizePacer,
}

/// The connection of the moment.
pub(crate) struct Link {
    pub(crate) out: Arc<OutQueue>,
    /// Shut down to end the connection's reader (`None` in tests).
    pub(crate) stream: Option<TcpStream>,
}

/// What the window shows besides the picture, in its title and over the picture's corner.
#[derive(Default)]
pub(crate) struct Notes {
    /// The connection was lost: how reconnecting goes. Shown first.
    pub(crate) link: Option<String>,
    /// A question waiting for an answer, until the time given.
    pub(crate) ask: Option<(String, Instant)>,
    /// A file being sent or received.
    pub(crate) progress: Option<String>,
    /// A short message, until the time given.
    pub(crate) toast: Option<(String, Instant)>,
}

impl Notes {
    pub(crate) fn current(&self, now: Instant) -> Option<&str> {
        fn live(n: &Option<(String, Instant)>, now: Instant) -> Option<&str> {
            n.as_ref().filter(|(_, until)| now < *until).map(|(t, _)| t.as_str())
        }
        self.link.as_deref().or(live(&self.ask, now)).or(self.progress.as_deref()).or(live(&self.toast, now))
    }

}

/// Files dropped on the window, being sent one after the other.
#[derive(Default)]
pub(crate) struct Uploads {
    pub(crate) queue: VecDeque<PathBuf>,
    pub(crate) running: bool,
    pub(crate) next_id: u32,
    /// Sent files waiting for the host's `FileResult`.
    pub(crate) sent: HashMap<u32, String>,
}

/// State shared between the session thread (connecting, then reading the host's messages),
/// the window thread and the helpers (clipboard, uploads).
pub(crate) struct Shared {
    pub(crate) fb: FrameLock<Framebuffer>,
    pub(crate) cursor: AtomicU8,
    pub(crate) cursor_changed: AtomicBool,
    /// Why the session ended, once it has; `closed_cv` wakes a reconnect waiting.
    pub(crate) closed: Mutex<Option<String>>,
    pub(crate) closed_cv: Condvar,
    pub(crate) waker: Box<dyn Wakeup>,
    /// What the next hello asks for: the user's choices, also those made during the session.
    pub(crate) opts: Mutex<ViewerOptions>,
    pub(crate) link: Mutex<Option<Link>>,
    /// The host's flags and monitors of the latest connection.
    pub(crate) flags: AtomicU32,
    pub(crate) monitors: AtomicU8,
    /// Counts connections: on a new one the window thread forgets the keys and buttons it sent.
    pub(crate) connections: AtomicU32,
    /// The quality the host last reported (`QUALITY_DEFAULT`: none).
    pub(crate) quality: AtomicU8,
    pub(crate) last_notice: Mutex<Option<Instant>>,
    pub(crate) notes: Mutex<Notes>,
    pub(crate) pull: Mutex<core::Pull>,
    pub(crate) uploads: Mutex<Uploads>,
    pub(crate) start: Instant,
}

impl Shared {
    pub(crate) fn new(w: usize, h: usize, waker: impl Wakeup + 'static) -> Shared {
        let fb = Framebuffer { w, h, px: LockedBuf::new(w * h * 4), dirty: None, resized: true, resizes: ResizePacer::new(Instant::now()) };
        Shared {
            fb: FrameLock::new(fb),
            cursor: AtomicU8::new(Cursor::Arrow as u8),
            cursor_changed: AtomicBool::new(false),
            closed: Mutex::new(None),
            closed_cv: Condvar::new(),
            waker: Box::new(waker),
            opts: Mutex::new(ViewerOptions::default()),
            link: Mutex::new(None),
            flags: AtomicU32::new(0),
            monitors: AtomicU8::new(1),
            connections: AtomicU32::new(0),
            quality: AtomicU8::new(QUALITY_DEFAULT),
            last_notice: Mutex::new(None),
            notes: Mutex::new(Notes::default()),
            pull: Mutex::new(core::Pull::default()),
            uploads: Mutex::new(Uploads::default()),
            start: Instant::now(),
        }
    }

    /// Ends the session with `reason` (the first one counts), and the connection of the moment.
    pub(crate) fn close(&self, reason: String) {
        let mut c = self.closed.lock().unwrap();
        if c.is_none() {
            *c = Some(reason);
        }
        if let Some(l) = self.link.lock().unwrap().as_ref() {
            l.out.close();
            if let Some(s) = &l.stream {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
        drop(c);
        self.closed_cv.notify_all();
        self.waker.wake();
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.lock().unwrap().is_some()
    }

    /// Waits `d` unless the session ends first; true if it did.
    pub(crate) fn wait_closed(&self, d: Duration) -> bool {
        let c = self.closed.lock().unwrap();
        self.closed_cv.wait_timeout_while(c, d, |c| c.is_none()).unwrap().0.is_some()
    }

    /// Makes `link` the connection of the moment, unless the session has ended (under the same
    /// lock `close` takes: a connection made meanwhile would not be shut down).
    pub(crate) fn install(&self, link: Link, flags: u32, monitors: usize) -> bool {
        let c = self.closed.lock().unwrap();
        if c.is_some() {
            return false;
        }
        *self.link.lock().unwrap() = Some(link);
        self.flags.store(flags, Ordering::SeqCst);
        self.monitors.store(monitors.min(255) as u8, Ordering::SeqCst);
        self.connections.fetch_add(1, Ordering::SeqCst);
        true
    }

    pub(crate) fn uninstall(&self) {
        self.link.lock().unwrap().take();
    }

    pub(crate) fn out(&self) -> Option<Arc<OutQueue>> {
        self.link.lock().unwrap().as_ref().map(|l| l.out.clone())
    }

    /// Sends `m` on the connection of the moment; while there is none it is dropped.
    pub(crate) fn send(&self, m: ClientMsg) -> bool {
        self.out().is_some_and(|o| o.send(m))
    }

    pub(crate) fn flags(&self) -> u32 {
        self.flags.load(Ordering::SeqCst)
    }

    /// Milliseconds since the session started, the clock of `Pull`.
    pub(crate) fn ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    pub(crate) fn notes(&self, f: impl FnOnce(&mut Notes)) {
        f(&mut self.notes.lock().unwrap());
        self.waker.wake();
    }

    /// Shows `text` for a few seconds (and logs it).
    pub(crate) fn toast(&self, text: String) {
        // It may name a local file: no control characters into the terminal or the title.
        let text = printable(&text);
        log!("{text}");
        self.notes(|n| n.toast = Some((text, Instant::now() + TOAST)));
    }

    /// The framebuffer, locked on the window thread / on the network thread (`FrameLock`).
    pub(crate) fn ui_fb(&self) -> MutexGuard<'_, Framebuffer> {
        self.fb.ui().unwrap()
    }

    pub(crate) fn reader_fb(&self) -> MutexGuard<'_, Framebuffer> {
        self.fb.reader().unwrap()
    }
}

pub(crate) fn union(a: Option<Rect>, b: Rect) -> Rect {
    match a {
        None => b,
        Some(d) => {
            let (x0, y0) = (d.x.min(b.x), d.y.min(b.y));
            let (x1, y1) = ((d.x + d.w).max(b.x + b.w), (d.y + d.h).max(b.y + b.h));
            Rect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 }
        }
    }
}

/// Plays the host's sound (when it was asked for). Problems are reported once and never end
/// the session.
#[derive(Default)]
pub(crate) struct Sound {
    pub(crate) rx: AudioReceiver,
    pub(crate) warned: bool,
}

impl Sound {
    pub(crate) fn play(&mut self, rate: u32, channels: u8, codec: u8, data: &[u8]) {
        if let Err(e) = self.rx.play(rate, channels, codec, data)
            && !std::mem::replace(&mut self.warned, true)
        {
            log!("cannot play the host's sound: {e}");
        }
    }
}

/// Applies a picture, cursor, clipboard or sound message from the host; returns the
/// acknowledgement to send, if any.
pub(crate) fn on_server_msg(
    shared: &Shared,
    dec: &mut TileDecoder,
    msg: ServerMsg,
    clip: Option<&Clipboard>,
    sound: Option<&mut Sound>,
) -> Result<Option<ClientMsg>> {
    match msg {
        ServerMsg::Tiles(p) => {
            let hdr = codec::parse_header(p)?;
            let size = (hdr.width, hdr.height);
            // A new size gets its buffer allocated and locked, and the old one wiped, outside
            // the lock `present` takes; under it only the buffers are swapped. Declared before
            // `fb`, so even an early return drops them after the lock is released.
            let (mut fresh, mut old) = (None, None);
            let mut fb = loop {
                let mut fb = shared.reader_fb();
                if (fb.w, fb.h) == size || fresh.is_some() {
                    break fb;
                }
                check_size(hdr.width, hdr.height)?;
                let wait = fb.resizes.wait(Instant::now());
                drop(fb);
                std::thread::sleep(wait);
                // This thread's own copy of the screen goes first, so that two screens' worth is
                // held at most: the old framebuffer and the new one, then the new one and a new copy.
                dec.forget();
                fresh = Some(LockedBuf::new(hdr.width * hdr.height * 4));
            };
            if (fb.w, fb.h) != size
                && let Some(px) = fresh.take()
            {
                log!("remote screen is now {}x{}", hdr.width, hdr.height);
                old = Some(std::mem::replace(&mut fb.px, px));
                (fb.w, fb.h) = size;
                fb.resized = true;
            }
            drop(fb);
            // A replaced (or unneeded) buffer is wiped with the lock released, and before this
            // thread makes its own copy of the screen at the new size.
            drop((old, fresh));
            // Decoded without the lock (`TileDecoder`): only copying the rects drawn takes it, a
            // band at a time, so `present` waits for one band at most.
            if let Some(b) = dec.decode(p, hdr.width, hdr.height)? {
                let mut at = (0, 0);
                loop {
                    let mut fb = shared.reader_fb();
                    if dec.copy(fb.px.as_mut_slice(), &mut at) {
                        fb.dirty = Some(union(fb.dirty, b));
                        break;
                    }
                }
            }
            if hdr.last {
                shared.waker.wake();
                return Ok(Some(ClientMsg::Ack(hdr.frame)));
            }
        }
        ServerMsg::Cursor(c) => {
            shared.cursor.store(c as u8, Ordering::SeqCst);
            shared.cursor_changed.store(true, Ordering::SeqCst);
            shared.waker.wake();
        }
        ServerMsg::Clipboard(t) => {
            if let Some(c) = clip {
                c.set(t);
            }
        }
        ServerMsg::Audio { rate, channels, codec, data, .. } => {
            if let Some(s) = sound {
                s.play(rate, channels, codec, data);
            }
        }
        _ => {}
    }
    Ok(None)
}

/// Files the host sends after `FilePull`, saved into `dir` (the Downloads folder's safe-rdp
/// folder, looked up for each file). Partial files are deleted when dropped: an unfinished one
/// with the connection.
#[derive(Default)]
pub(crate) struct Downloads {
    pub(crate) active: HashMap<u32, files::Incoming>,
    pub(crate) dir: Option<PathBuf>,
}

impl Downloads {
    pub(crate) fn begin(&mut self, shared: &Shared, id: u32, size: u64, name: &str) {
        // Not in a view-only session, the user's or the host's.
        let flags = shared.flags();
        let allowed = flags & F_FILES != 0 && flags & F_VIEW_ONLY == 0 && !shared.opts.lock().unwrap().view_only;
        if !allowed || self.active.contains_key(&id) || self.active.len() >= MAX_DOWNLOADS {
            log!("ignored a file from the host: not allowed, or too many transfers at once");
            return;
        }
        let accepted = shared.pull.lock().unwrap().begin(shared.ms()).is_some();
        if !accepted {
            log!("ignored a file the host sent without being asked");
            if shared.pull.lock().unwrap().tell_refused() {
                shared.toast("files from the host came too late: press Ctrl+Alt+P again".into());
            }
            return;
        }
        let dir = match &self.dir {
            Some(d) => Ok(d.clone()),
            None => files::transfer_dir(),
        };
        let shown = printable(name);
        match dir.and_then(|dir| files::Incoming::begin(&dir, id, size, name)) {
            Ok(inc) => {
                self.active.insert(id, inc);
                self.progress(shared);
            }
            Err(e) => shared.toast(format!("cannot receive {shown}: {e}")),
        }
    }

    pub(crate) fn data(&mut self, shared: &Shared, id: u32, data: &[u8]) {
        let Some(inc) = self.active.get_mut(&id) else { return };
        shared.pull.lock().unwrap().progress(shared.ms());
        if let Err(e) = inc.write(data) {
            let name = printable(&inc.name);
            self.active.remove(&id);
            shared.toast(format!("cannot receive {name}: {e}"));
        }
        self.progress(shared);
    }

    pub(crate) fn end(&mut self, shared: &Shared, id: u32, sha256: &[u8; 32]) {
        let Some(inc) = self.active.remove(&id) else { return };
        shared.pull.lock().unwrap().progress(shared.ms());
        let name = printable(&inc.name);
        match inc.finish(sha256) {
            Ok(path) => shared.toast(format!("received {}", printable(&path.display().to_string()))),
            Err(e) => shared.toast(format!("cannot receive {name}: {e}")),
        }
        self.progress(shared);
    }

    pub(crate) fn progress(&self, shared: &Shared) {
        let p = self.active.values().next().map(|i| format!("receiving {} ({} %)", printable(&i.name), core::percent(i.received(), i.size)));
        shared.notes(|n| n.progress = p);
    }
}

impl Drop for Downloads {
    fn drop(&mut self) {
        if !self.active.is_empty() {
            log!("{} unfinished file(s) from the host discarded", self.active.len());
        }
    }
}

/// How a connection's reading ended: a link problem is classified as the other viewers do; a
/// message that cannot be decoded is the host's fault, and reconnecting would not help.
pub(crate) type ReadEnd = (EndKind, Error);

pub(crate) fn fatal(e: Error) -> ReadEnd {
    (EndKind::Fatal, e)
}

/// Reads the host's messages until the connection ends.
pub(crate) fn net_loop(reader: &mut RecordReader<TcpStream>, shared: &Shared, out: &OutQueue, clip: Option<&Clipboard>) -> std::result::Result<(), ReadEnd> {
    let mut dec = TileDecoder::new().map_err(fatal)?;
    let mut sound: Option<Sound> = None;
    let mut downloads = Downloads::default();
    loop {
        let rec = reader.recv().map_err(|e| (core::classify_link_error(&e), e))?;
        let msg = ServerMsg::decode(rec).map_err(fatal)?;
        let reply = match msg {
            ServerMsg::Notice(t) => {
                *shared.last_notice.lock().unwrap() = Some(Instant::now());
                shared.toast(format!("host: {}", printable(&t)));
                None
            }
            ServerMsg::State { key, value } => {
                if key == SET_QUALITY && value <= QUALITY_LOW {
                    shared.quality.store(value as u8, Ordering::SeqCst);
                }
                let (reply, note) = on_state(&mut shared.opts.lock().unwrap(), key, value);
                if let Some(n) = note {
                    shared.toast(n);
                }
                reply
            }
            ServerMsg::FileBegin { id, size, name } => {
                downloads.begin(shared, id, size, &name);
                None
            }
            ServerMsg::FileData { id, data } => {
                downloads.data(shared, id, data);
                None
            }
            ServerMsg::FileEnd { id, sha256 } => {
                downloads.end(shared, id, &sha256);
                None
            }
            ServerMsg::FileResult { id, ok, message } => {
                file_result(shared, id, ok, &message);
                None
            }
            msg => {
                if matches!(msg, ServerMsg::Audio { .. }) {
                    // Only sound that is asked for, from a host that offers it: turned off, it
                    // stops whether or not the host stops sending it.
                    if !shared.opts.lock().unwrap().audio || shared.flags() & F_AUDIO == 0 {
                        sound = None;
                    } else if sound.is_none() {
                        sound = Some(Sound::default());
                    }
                }
                on_server_msg(shared, &mut dec, msg, clip, sound.as_mut()).map_err(fatal)?
            }
        };
        if let Some(reply) = reply {
            let _ = out.send(reply);
        }
    }
}

pub(crate) fn file_result(shared: &Shared, id: u32, ok: bool, message: &str) {
    let Some(name) = shared.uploads.lock().unwrap().sent.remove(&id) else {
        log!("file result for an unknown transfer {id}");
        return;
    };
    let message = printable(message);
    if ok {
        shared.toast(format!("sent {name} ({message})"));
    } else {
        shared.toast(format!("the host did not take {name}: {message}"));
    }
}

/// Queues dropped files for the host, starting the uploader thread if needed.
pub(crate) fn queue_upload(shared: &Arc<Shared>, paths: Vec<PathBuf>) {
    let mut u = shared.uploads.lock().unwrap();
    let room = MAX_BATCH.saturating_sub(u.queue.len());
    if paths.len() > room {
        let left = paths.len() - room;
        shared.toast(format!("{left} file(s) not sent: {MAX_BATCH} are waiting already"));
    }
    u.queue.extend(paths.into_iter().take(room));
    if !u.running {
        u.running = true;
        let s = shared.clone();
        if std::thread::Builder::new().name("upload".into()).spawn(move || uploader(&s)).is_err() {
            u.running = false;
            u.queue.clear();
        }
    }
}

pub(crate) fn uploader(shared: &Shared) {
    loop {
        let (path, id) = {
            let mut u = shared.uploads.lock().unwrap();
            let Some(path) = u.queue.pop_front() else {
                u.running = false;
                return;
            };
            u.next_id = u.next_id.wrapping_add(1).max(1);
            (path, u.next_id)
        };
        let shown = printable(&path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string()));
        let r = match shared.out() {
            Some(out) => send_file(shared, &out, &path, id),
            None => Ok(false),
        };
        shared.notes(|n| n.progress = None);
        match r {
            Ok(true) => {}
            Ok(false) => {
                shared.uploads.lock().unwrap().queue.clear();
                shared.toast(format!("cannot send {shown}: the connection was lost"));
            }
            Err(e) => shared.toast(format!("cannot send {shown}: {e}")),
        }
    }
}

/// Sends one file in bulk messages on `out`. Ok(false): that connection ended meanwhile.
pub(crate) fn send_file(shared: &Shared, out: &OutQueue, path: &Path, id: u32) -> Result<bool> {
    let mut f = files::Outgoing::open(path, id)?;
    let (name, size) = (printable(&f.name), f.size);
    if !out.send_bulk(ClientMsg::FileBegin { id, size, name: f.name.clone() }) {
        return Ok(false);
    }
    // Registered before the data goes out, so a fast FileResult finds it.
    {
        let mut u = shared.uploads.lock().unwrap();
        if u.sent.len() >= 1024 {
            u.sent.clear();
        }
        u.sent.insert(id, name.clone());
    }
    let mut buf = Vec::new();
    let r = (|| -> Result<bool> {
        while f.next_chunk(&mut buf)? {
            for part in buf.chunks(core::FILE_MSG_CHUNK) {
                if !out.send_bulk(ClientMsg::FileData { id, data: part.to_vec() }) {
                    return Ok(false);
                }
            }
            let p = format!("sending {name} ({} %)", core::percent(f.sent(), size));
            shared.notes(|n| n.progress = Some(p));
        }
        Ok(true)
    })();
    crate::util::wipe(&mut buf);
    match r {
        Ok(true) => Ok(out.send_bulk(ClientMsg::FileEnd { id, sha256: f.finish() })),
        Ok(false) => {
            shared.uploads.lock().unwrap().sent.remove(&id);
            Ok(false)
        }
        Err(e) => {
            // Make the host discard what it has (the checksum cannot match), quietly.
            shared.uploads.lock().unwrap().sent.remove(&id);
            out.send_bulk(ClientMsg::FileEnd { id, sha256: [0; 32] });
            Err(e)
        }
    }
}

/// One connection, until it ends: how and why.
pub(crate) fn connection(shared: &Shared, conn: Connection, clip: Option<&Clipboard>) -> (EndKind, String) {
    let Connection { stream, mut reader, mut writer, flags, monitors, .. } = conn;
    let out = Arc::new(OutQueue::default());
    let installed = match stream.try_clone() {
        Ok(s) => shared.install(Link { out: out.clone(), stream: Some(s) }, flags, monitors.len()),
        Err(e) => return (EndKind::Network, e.to_string()),
    };
    if !installed {
        let _ = stream.shutdown(Shutdown::Both);
        return (EndKind::Closed, String::new());
    }
    // Shared with the Windows viewer: acks keep only the newest, and a host that stops reading
    // ends the connection instead of making the queue grow without end.
    let (queue, ender) = (out.clone(), stream.try_clone());
    // What made the writer stop, when that came first: the reader then only saw the shutdown.
    let failed = Arc::new(Mutex::new(None));
    let failure = failed.clone();
    let writer_thread = std::thread::Builder::new().name("send".into()).spawn(move || {
        // One buffer, not copied as it grows anew for every message.
        let mut b = Vec::with_capacity(64);
        let r = (|| -> Result<()> {
            loop {
                let m = match queue.next(Duration::from_secs(5)) {
                    Next::Msg(m) => m,
                    Next::Idle => ClientMsg::Ping(0),
                    Next::Closed => return Ok(()),
                };
                b.clear();
                m.encode(&mut b);
                wipe_message(m);
                let sent = writer.send(&b);
                // Keystrokes, clipboard text and file data: no plaintext left behind.
                crate::util::wipe(&mut b);
                sent?;
            }
        })();
        if let Err(e) = r {
            *failure.lock().unwrap() = Some(e);
        }
        // The reader stops with it: nothing more would reach the host (also once the queue
        // gave up on a host that stopped reading).
        if let Ok(s) = ender {
            let _ = s.shutdown(Shutdown::Both);
        }
    });
    let r = match &writer_thread {
        Ok(_) => net_loop(&mut reader, shared, &out, clip),
        Err(e) => Err(fatal(Error::msg(e.to_string()))),
    };
    let written = failed.lock().unwrap().take();
    out.close();
    let _ = stream.shutdown(Shutdown::Both);
    if let Ok(h) = writer_thread {
        let _ = h.join();
    }
    shared.uninstall();
    shared.notes(|n| n.progress = None);
    // What this connection's host was asked or told ends with it.
    shared.uploads.lock().unwrap().sent.clear();
    *shared.pull.lock().unwrap() = core::Pull::default();
    match r {
        Ok(()) => (EndKind::Closed, "the host closed the connection".into()),
        Err((EndKind::Fatal, e)) => (EndKind::Fatal, e.to_string()),
        Err(_) if out.stalled() => (EndKind::Network, core::STALLED.into()),
        Err((kind, e)) => match written {
            Some(w) => (core::classify_link_error(&w), w.to_string()),
            None if kind == EndKind::Closed => (kind, "the host closed the connection".into()),
            None => (kind, e.to_string()),
        },
    }
}

/// Wipes what a message sent carried of the user's: clipboard text, file data.
pub(crate) fn wipe_message(m: ClientMsg) {
    match m {
        ClientMsg::Clipboard(t) => {
            let mut b = t.into_bytes();
            crate::util::wipe(&mut b);
        }
        ClientMsg::FileData { mut data, .. } => crate::util::wipe(&mut data),
        _ => {}
    }
}

/// Window title from the host's (untrusted) name.
pub(crate) fn title(host_name: &str, target: &str) -> String {
    let name: String = printable(host_name).chars().take(64).collect();
    if name.is_empty() || name == target { format!("safe-rdp - {target}") } else { format!("safe-rdp - {name} ({target})") }
}

/// Runs connections, and reconnects, until the session ends (`Shared::close`).
pub(crate) fn control(shared: &Shared, target: &str, psk: &Secret<32>, mut conn: Connection, clip: Option<&Clipboard>) {
    let mut reconnected = false;
    loop {
        let announced = conn.flags & F_INSTANCE != 0;
        let started = Instant::now();
        let (kind, reason) = connection(shared, conn, clip);
        if shared.is_closed() {
            return;
        }
        let since_notice = shared.last_notice.lock().unwrap().map(|t| t.elapsed());
        if !core::should_reconnect(kind, started.elapsed(), reconnected, since_notice) {
            return shared.close(reason);
        }
        log!("connection lost: {reason}");
        shared.notes(|n| n.link = Some(reconnect_note(&reason)));
        let since = Instant::now();
        let (mut attempt, mut unanswered) = (0, false);
        conn = loop {
            if shared.wait_closed(core::reconnect_delay(attempt)) {
                return;
            }
            let named = announced && !unanswered;
            let attempt_opts = {
                let o = shared.opts.lock().unwrap();
                ViewerOptions { reconnect: true, instance_in_hello: named, ..*o }
            };
            match core::connect(target, &attempt_opts, psk).and_then(|c| check_size(c.width, c.height).map(|()| c)) {
                Ok(c) => break c,
                Err(e) => {
                    let text = e.to_string();
                    log!("reconnect failed: {text}");
                    attempt += 1;
                    unanswered |= text == core::HELLO_UNANSWERED;
                    // Turned away without the instance: the host knows instances after all, and
                    // the live session may be ours. Named, the next try can take it back.
                    let name_again = announced && !named && text.starts_with(core::REFUSED);
                    if name_again {
                        unanswered = false;
                    }
                    if !(name_again || core::retryable(&e)) || since.elapsed() >= core::RECONNECT_FOR {
                        return shared.close(text);
                    }
                    shared.notes(|n| n.link = Some(reconnect_note(&text)));
                }
            }
        };
        log!("reconnected");
        shared.notes(|n| n.link = None);
        reconnected = true;
    }
}
