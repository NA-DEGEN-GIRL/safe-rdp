//! Viewer: an X11 window that shows the remote screen, scaled to fit and letterboxed, and
//! forwards keyboard and mouse.
//!
//! A lost connection is made again, as the other viewers do (`viewer::should_reconnect`): the
//! window stays, showing the last picture and how reconnecting goes.
//!
//! Hotkeys (Ctrl and Alt alone held with the key; handled locally, never forwarded):
//!   Ctrl+Alt+Enter  toggle full screen (the keyboard is grabbed while full screen and focused)
//!   Ctrl+Alt+End    send Ctrl+Alt+Del to the host (service mode only)
//!   Ctrl+Alt+1..9   show the host's monitor 1..9; Ctrl+Alt+0 all of them (only with a host of
//!                   several monitors, and a monitor it has: otherwise the keys reach the host)
//!   Ctrl+Alt+P      get the files copied on the host (saved in Downloads/safe-rdp)
//!   Ctrl+Alt+S      sound on/off
//!   Ctrl+Alt+Q      next picture quality (lossless, balanced, low)
//!   Ctrl+Alt+B      privacy mode on/off (the host's screen blanked)
//! Files dropped on the window (from a file manager) are sent to the host once Enter is pressed
//! in the window (Esc: not): any program on the display can fake a drop, none can fake that key.

use super::clipboard::Clipboard;
use super::keymap::{
    self, KEY_END, KEY_ENTER, KEY_KPENTER, KEY_LEFTALT, KEY_LEFTCTRL, KEY_LEFTMETA, KEY_LEFTSHIFT, KEY_RIGHTALT, KEY_RIGHTCTRL, KEY_RIGHTMETA,
    X_KEYCODE_OFFSET,
};
use super::mem::LockedBuf;
use super::x11::{self, Conn, Event, Ext, ShmSegment, Target, Wake, Waker};
use crate::audio::AudioReceiver;
use crate::channel::RecordReader;
use crate::codec::{self, Rect};
use crate::files;
use crate::log;
use crate::proto::*;
use crate::util::{Error, Result, Secret};
use crate::viewer::{self as core, Connection, EndKind, FrameLock, Next, OutQueue, ResizePacer, TileDecoder, ViewerOptions};
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{Shutdown, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const XK_HANGUL: u32 = 0xff31;
const XK_HANGUL_HANJA: u32 = 0xff34;
/// FocusIn/FocusOut modes: a focus change made while the keyboard was free, or while it was
/// grabbed (the other two modes are a grab or ungrab itself).
const NOTIFY_NORMAL: u8 = 0;
const NOTIFY_WHILE_GRABBED: u8 = 3;
/// Largest remote screen accepted (two 8K screens side by side), bounding what a host can make
/// the viewer allocate.
const MAX_PIXELS: usize = 2 * 7680 * 4320;
const MAX_DOWNLOADS: usize = 8;
/// How long a short message stays in the title and over the picture.
const TOAST: Duration = Duration::from_secs(4);
/// Most of a dropped `text/uri-list` read: some thousand paths.
const MAX_DROP_LIST: usize = 256 << 10;
/// How long closing the window waits for the session thread: one in the middle of a reconnect
/// attempt may take its handshake's time, and the process ends anyway.
const CLOSE_WAIT: Duration = Duration::from_secs(2);
/// Most files one drop sends, and most waiting to be sent (as in the Windows viewer).
const MAX_BATCH: usize = 1000;
/// How long a drop waits for Enter.
const ASK_FOR: Duration = Duration::from_secs(60);

// evdev codes of the hotkeys besides those in `keymap`.
const KEY_ESC: u16 = 1;
const KEY_RIGHTSHIFT: u16 = 54;
const KEY_1: u16 = 2;
const KEY_9: u16 = 10;
const KEY_0: u16 = 11;
const KEY_Q: u16 = 16;
const KEY_P: u16 = 25;
const KEY_S: u16 = 31;
const KEY_B: u16 = 48;

/// What a Ctrl+Alt hotkey does.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Hotkey {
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
fn hotkey(evdev: u16) -> Option<Hotkey> {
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
fn local_hotkey(evdev: u16, monitors: u8) -> Option<Hotkey> {
    match hotkey(evdev)? {
        Hotkey::Monitor(m) if monitors < 2 || (m != MONITOR_ALL && m >= monitors) => None,
        h => Some(h),
    }
}

/// What a drop of `paths` asks before anything is sent.
fn drop_question(paths: &[PathBuf], cut: bool) -> String {
    let first = paths.first().and_then(|p| p.file_name()).map(|n| printable(&n.to_string_lossy())).unwrap_or_default();
    let more = match paths.len() {
        0 | 1 => String::new(),
        n => format!(" (+{} more{})", n - 1, if cut { ", the first 1000 of those dropped" } else { "" }),
    };
    format!("send {first}{more} to the host? Enter: send, Esc: do not")
}

/// The quality after `q` (a `QUALITY_*`; the host's own choice counts as balanced, its default).
fn next_quality(q: u8) -> u32 {
    match q as u32 {
        QUALITY_LOSSLESS => QUALITY_BALANCED,
        QUALITY_LOW => QUALITY_LOSSLESS,
        _ => QUALITY_LOW,
    }
}

fn quality_name(q: u32) -> &'static str {
    match q {
        QUALITY_LOSSLESS => "lossless",
        QUALITY_LOW => "low",
        _ => "balanced",
    }
}

fn monitor_name(m: u8) -> String {
    if m == MONITOR_ALL { "all monitors".into() } else { format!("monitor {}", m as u32 + 1) }
}

/// What the window shows while reconnecting, after `why` the connection was lost (or the last
/// attempt failed): the host's words cut short, without control characters.
fn reconnect_note(why: &str) -> String {
    let why: String = printable(why).chars().take(120).collect();
    if why.is_empty() { "reconnecting...".into() } else { format!("reconnecting ({why})...") }
}

/// A setting's state as the host confirms it (`ServerMsg::State`), applied to `opts` (what the
/// next hello asks for): what to answer, and what to tell the user. Sound and the privacy
/// screen stay the user's choice, as in the other viewers: the host may confirm or end them,
/// never start them, and is not believed when it says that something nobody asked for is
/// unavailable (it could have that shown as often as it likes).
fn on_state(opts: &mut ViewerOptions, key: u8, value: u32) -> (Option<ClientMsg>, Option<String>) {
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

/// `%XX` escapes decoded; `None` for a malformed one.
fn percent_decode(s: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            let digit = |c: u8| (c as char).to_digit(16);
            out.push((digit(hex[0])? * 16 + digit(hex[1])?) as u8);
            i += 3;
        } else {
            out.push(s[i]);
            i += 1;
        }
    }
    Some(out)
}

/// The local path a `file:` URI names: of this machine only (no host, or `localhost`), absolute
/// and without NULs.
fn file_uri_path(uri: &[u8]) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let rest = uri.strip_prefix(b"file:")?;
    let path = match rest.strip_prefix(b"//") {
        Some(r) => {
            let slash = r.iter().position(|&c| c == b'/')?;
            if !(slash == 0 || r[..slash].eq_ignore_ascii_case(b"localhost")) {
                return None;
            }
            &r[slash..]
        }
        None => rest,
    };
    let path = percent_decode(path)?;
    if path.first() != Some(&b'/') || path.contains(&0) {
        return None;
    }
    Some(PathBuf::from(std::ffi::OsString::from_vec(path)))
}

/// The local files a dropped `text/uri-list` names (RFC 2483: a URI a line, `#` for comments),
/// and how many entries were not local files (another machine's, a web page).
fn dropped_files(list: &[u8]) -> (Vec<PathBuf>, usize) {
    let (mut paths, mut refused) = (Vec::new(), 0);
    for line in list.split(|&c| c == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line).trim_ascii();
        if line.is_empty() || line.starts_with(b"#") {
            continue;
        }
        match file_uri_path(line) {
            Some(p) => paths.push(p),
            None => refused += 1,
        }
    }
    (paths, refused)
}

fn check_size(w: usize, h: usize) -> Result<()> {
    if w * h > MAX_PIXELS {
        crate::bail!("remote screen {w}x{h} is too large");
    }
    Ok(())
}

/// Whether a FocusOut means keys now go to another window: the focus moved away from this
/// window, or from the pointer-root focus it was getting keys through. Grabs and ungrabs
/// (our own included) move no focus.
fn focus_moved_away(detail: u8, mode: u8) -> bool {
    detail != x11::NOTIFY_INFERIOR && moves_focus(mode)
}

/// Whether a focus event of `mode` reports the focus moving (FocusIn: keys now come to this
/// window). Those of a grab or ungrab do not: another client grabbing the keyboard on the root
/// sends a FocusIn (detail Pointer) to the window under the pointer, which has no focus.
fn moves_focus(mode: u8) -> bool {
    matches!(mode, NOTIFY_NORMAL | NOTIFY_WHILE_GRABBED)
}

/// Whether a FocusIn gives this window the keyboard: the focus moved here. Under a window
/// manager not a focus moved to the root (or PointerRoot) while the pointer is over this
/// window (detail Pointer), as in GTK: keys come here only until the pointer leaves, which
/// nothing tells this window, so a full-screen grab taken then would keep what is typed into
/// the window focused next. Without a window manager that is how keys come at all.
fn gains_focus(detail: u8, mode: u8, has_wm: bool) -> bool {
    moves_focus(mode) && !(has_wm && detail == x11::NOTIFY_POINTER)
}

/// Whether after a FocusOut the keys held now are released elsewhere: the focus moved away, or
/// another client grabbed the keyboard. A grab's FocusOut with detail Pointer is left out: our
/// own grab sends one under a pointer-root focus, while the keys still come here.
fn keys_released_elsewhere(detail: u8, mode: u8) -> bool {
    focus_moved_away(detail, mode)
        || (detail != x11::NOTIFY_INFERIOR && detail != x11::NOTIFY_POINTER && mode != x11::NOTIFY_UNGRAB)
}

/// Whether a window manager runs, as EWMH tells: the root's _NET_SUPPORTING_WM_CHECK names a
/// window whose own _NET_SUPPORTING_WM_CHECK names itself. One that crashed leaves the root's
/// property behind, naming a window that is gone.
fn wm_running(conn: &mut Conn) -> Result<bool> {
    let check = conn.atom("_NET_SUPPORTING_WM_CHECK")?;
    let root = conn.root();
    let named = |p: &x11::Property| <[u8; 4]>::try_from(&p.value[..]).ok().map(u32::from_le_bytes);
    let Some(child) = named(&conn.get_property(root, check, x11::ATOM_WINDOW, 4, false)?) else { return Ok(false) };
    Ok(conn.try_get_property(child, check, x11::ATOM_WINDOW, 4, false)?.is_ok_and(|p| named(&p) == Some(child)))
}

/// Cursor-font glyphs for the mirrored shapes (`None`: inherit the desktop's themed arrow).
fn cursor_glyph(c: Cursor) -> Option<u16> {
    Some(match c {
        Cursor::Hidden | Cursor::Arrow => return None,
        Cursor::IBeam => 152,                    // xterm
        Cursor::Wait | Cursor::AppStarting => 150, // watch
        Cursor::Cross => 34,                     // crosshair
        Cursor::UpArrow => 114,                  // sb_up_arrow
        Cursor::SizeNwse => 14,                  // bottom_right_corner
        Cursor::SizeNesw => 12,                  // bottom_left_corner
        Cursor::SizeWe => 108,                   // sb_h_double_arrow
        Cursor::SizeNs => 116,                   // sb_v_double_arrow
        Cursor::SizeAll => 52,                   // fleur
        Cursor::No => 0,                         // X_cursor
        Cursor::Hand => 60,                      // hand2
        Cursor::Help => 92,                      // question_arrow
    })
}

/// The remote screen as last decoded.
struct Framebuffer {
    w: usize,
    h: usize,
    px: LockedBuf,
    dirty: Option<Rect>,
    /// The remote size changed: everything must be rescaled.
    resized: bool,
    resizes: ResizePacer,
}

/// The connection of the moment.
struct Link {
    out: Arc<OutQueue>,
    /// Shut down to end the connection's reader (`None` in tests).
    stream: Option<TcpStream>,
}

/// What the window shows besides the picture, in its title and over the picture's corner.
#[derive(Default)]
struct Notes {
    /// The connection was lost: how reconnecting goes. Shown first.
    link: Option<String>,
    /// A question waiting for an answer, until the time given.
    ask: Option<(String, Instant)>,
    /// A file being sent or received.
    progress: Option<String>,
    /// A short message, until the time given.
    toast: Option<(String, Instant)>,
}

impl Notes {
    fn current(&self, now: Instant) -> Option<&str> {
        fn live(n: &Option<(String, Instant)>, now: Instant) -> Option<&str> {
            n.as_ref().filter(|(_, until)| now < *until).map(|(t, _)| t.as_str())
        }
        self.link.as_deref().or(live(&self.ask, now)).or(self.progress.as_deref()).or(live(&self.toast, now))
    }

    /// When the shown text changes by itself (a toast or a question running out), if it does.
    fn changes_in(&self, now: Instant) -> Option<Duration> {
        [&self.ask, &self.toast].into_iter().filter_map(|n| n.as_ref().and_then(|(_, until)| until.checked_duration_since(now))).min()
    }
}

/// Files dropped on the window, being sent one after the other.
#[derive(Default)]
struct Uploads {
    queue: VecDeque<PathBuf>,
    running: bool,
    next_id: u32,
    /// Sent files waiting for the host's `FileResult`.
    sent: HashMap<u32, String>,
}

/// State shared between the session thread (connecting, then reading the host's messages),
/// the window thread and the helpers (clipboard, uploads).
struct Shared {
    fb: FrameLock<Framebuffer>,
    cursor: AtomicU8,
    cursor_changed: AtomicBool,
    /// Why the session ended, once it has; `closed_cv` wakes a reconnect waiting.
    closed: Mutex<Option<String>>,
    closed_cv: Condvar,
    waker: Waker,
    /// What the next hello asks for: the user's choices, also those made during the session.
    opts: Mutex<ViewerOptions>,
    link: Mutex<Option<Link>>,
    /// The host's flags and monitors of the latest connection.
    flags: AtomicU32,
    monitors: AtomicU8,
    /// Counts connections: on a new one the window thread forgets the keys and buttons it sent.
    connections: AtomicU32,
    /// The quality the host last reported (`QUALITY_DEFAULT`: none).
    quality: AtomicU8,
    last_notice: Mutex<Option<Instant>>,
    notes: Mutex<Notes>,
    pull: Mutex<core::Pull>,
    uploads: Mutex<Uploads>,
    start: Instant,
}

impl Shared {
    fn new(w: usize, h: usize, waker: Waker) -> Shared {
        let fb = Framebuffer { w, h, px: LockedBuf::new(w * h * 4), dirty: None, resized: true, resizes: ResizePacer::new(Instant::now()) };
        Shared {
            fb: FrameLock::new(fb),
            cursor: AtomicU8::new(Cursor::Arrow as u8),
            cursor_changed: AtomicBool::new(false),
            closed: Mutex::new(None),
            closed_cv: Condvar::new(),
            waker,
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
    fn close(&self, reason: String) {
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

    fn is_closed(&self) -> bool {
        self.closed.lock().unwrap().is_some()
    }

    /// Waits `d` unless the session ends first; true if it did.
    fn wait_closed(&self, d: Duration) -> bool {
        let c = self.closed.lock().unwrap();
        self.closed_cv.wait_timeout_while(c, d, |c| c.is_none()).unwrap().0.is_some()
    }

    /// Makes `link` the connection of the moment, unless the session has ended (under the same
    /// lock `close` takes: a connection made meanwhile would not be shut down).
    fn install(&self, link: Link, flags: u32, monitors: usize) -> bool {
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

    fn uninstall(&self) {
        self.link.lock().unwrap().take();
    }

    fn out(&self) -> Option<Arc<OutQueue>> {
        self.link.lock().unwrap().as_ref().map(|l| l.out.clone())
    }

    /// Sends `m` on the connection of the moment; while there is none it is dropped.
    fn send(&self, m: ClientMsg) -> bool {
        self.out().is_some_and(|o| o.send(m))
    }

    fn flags(&self) -> u32 {
        self.flags.load(Ordering::SeqCst)
    }

    /// Milliseconds since the session started, the clock of `Pull`.
    fn ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    fn notes(&self, f: impl FnOnce(&mut Notes)) {
        f(&mut self.notes.lock().unwrap());
        self.waker.wake();
    }

    /// Shows `text` for a few seconds (and logs it).
    fn toast(&self, text: String) {
        // It may name a local file: no control characters into the terminal or the title.
        let text = printable(&text);
        log!("{text}");
        self.notes(|n| n.toast = Some((text, Instant::now() + TOAST)));
    }

    /// The framebuffer, locked on the window thread / on the network thread (`FrameLock`).
    fn ui_fb(&self) -> MutexGuard<'_, Framebuffer> {
        self.fb.ui().unwrap()
    }

    fn reader_fb(&self) -> MutexGuard<'_, Framebuffer> {
        self.fb.reader().unwrap()
    }
}

fn union(a: Option<Rect>, b: Rect) -> Rect {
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
struct Sound {
    rx: AudioReceiver,
    warned: bool,
}

impl Sound {
    fn play(&mut self, rate: u32, channels: u8, codec: u8, data: &[u8]) {
        if let Err(e) = self.rx.play(rate, channels, codec, data)
            && !std::mem::replace(&mut self.warned, true)
        {
            log!("cannot play the host's sound: {e}");
        }
    }
}

/// Applies a picture, cursor, clipboard or sound message from the host; returns the
/// acknowledgement to send, if any.
fn on_server_msg(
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
struct Downloads {
    active: HashMap<u32, files::Incoming>,
    dir: Option<PathBuf>,
}

impl Downloads {
    fn begin(&mut self, shared: &Shared, id: u32, size: u64, name: &str) {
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

    fn data(&mut self, shared: &Shared, id: u32, data: &[u8]) {
        let Some(inc) = self.active.get_mut(&id) else { return };
        shared.pull.lock().unwrap().progress(shared.ms());
        if let Err(e) = inc.write(data) {
            let name = printable(&inc.name);
            self.active.remove(&id);
            shared.toast(format!("cannot receive {name}: {e}"));
        }
        self.progress(shared);
    }

    fn end(&mut self, shared: &Shared, id: u32, sha256: &[u8; 32]) {
        let Some(inc) = self.active.remove(&id) else { return };
        shared.pull.lock().unwrap().progress(shared.ms());
        let name = printable(&inc.name);
        match inc.finish(sha256) {
            Ok(path) => shared.toast(format!("received {}", printable(&path.display().to_string()))),
            Err(e) => shared.toast(format!("cannot receive {name}: {e}")),
        }
        self.progress(shared);
    }

    fn progress(&self, shared: &Shared) {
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
type ReadEnd = (EndKind, Error);

fn fatal(e: Error) -> ReadEnd {
    (EndKind::Fatal, e)
}

/// Reads the host's messages until the connection ends.
fn net_loop(reader: &mut RecordReader<TcpStream>, shared: &Shared, out: &OutQueue, clip: Option<&Clipboard>) -> std::result::Result<(), ReadEnd> {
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

fn file_result(shared: &Shared, id: u32, ok: bool, message: &str) {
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
fn queue_upload(shared: &Arc<Shared>, paths: Vec<PathBuf>) {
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

fn uploader(shared: &Shared) {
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
fn send_file(shared: &Shared, out: &OutQueue, path: &Path, id: u32) -> Result<bool> {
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
fn connection(shared: &Shared, conn: Connection, clip: Option<&Clipboard>) -> (EndKind, String) {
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
fn wipe_message(m: ClientMsg) {
    match m {
        ClientMsg::Clipboard(t) => {
            let mut b = t.into_bytes();
            crate::util::wipe(&mut b);
        }
        ClientMsg::FileData { mut data, .. } => crate::util::wipe(&mut data),
        _ => {}
    }
}

/// Source span `[a, b)` that destination index `i` covers when `s` pixels are scaled to `d`.
fn span(i: usize, s: usize, d: usize) -> (usize, usize) {
    let a = (i * s / d).min(s - 1);
    let b = ((i + 1) * s / d).clamp(a + 1, s);
    (a, b)
}

/// Scales the destination rows/columns `[x0, x1) x [y0, y1)` of `src` (`sw*sh` BGRA) into `dst`
/// (`dw*dh` BGRA): box-filtered when shrinking, nearest neighbour when enlarging.
#[allow(clippy::too_many_arguments)]
fn scale_region(src: &[u8], sw: usize, sh: usize, dst: &mut [u8], dw: usize, dh: usize, (x0, y0, x1, y1): (usize, usize, usize, usize)) {
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 || x0 >= x1 || y0 >= y1 || x1 > dw || y1 > dh {
        return;
    }
    if (sw, sh) == (dw, dh) {
        for y in y0..y1 {
            dst[(y * dw + x0) * 4..(y * dw + x1) * 4].copy_from_slice(&src[(y * sw + x0) * 4..(y * sw + x1) * 4]);
        }
        return;
    }
    let cols: Vec<(usize, usize)> = (x0..x1).map(|x| span(x, sw, dw)).collect();
    for y in y0..y1 {
        let (sy0, sy1) = span(y, sh, dh);
        let out = &mut dst[(y * dw + x0) * 4..(y * dw + x1) * 4];
        for (o, &(sx0, sx1)) in out.as_chunks_mut::<4>().0.iter_mut().zip(&cols) {
            if sy1 - sy0 == 1 && sx1 - sx0 == 1 {
                let p = (sy0 * sw + sx0) * 4;
                o.copy_from_slice(&[src[p], src[p + 1], src[p + 2], 255]);
                continue;
            }
            let mut acc = [0u32; 3];
            for sy in sy0..sy1 {
                for px in src[(sy * sw + sx0) * 4..(sy * sw + sx1) * 4].as_chunks::<4>().0 {
                    acc[0] += px[0] as u32;
                    acc[1] += px[1] as u32;
                    acc[2] += px[2] as u32;
                }
            }
            let n = ((sy1 - sy0) * (sx1 - sx0)) as u32;
            o.copy_from_slice(&[((acc[0] + n / 2) / n) as u8, ((acc[1] + n / 2) / n) as u8, ((acc[2] + n / 2) / n) as u8, 255]);
        }
    }
}

/// Letterboxed position `(x, y, w, h)` of an `fw*fh` image inside a `cw*ch` window.
fn dest_rect(cw: usize, ch: usize, fw: usize, fh: usize) -> (usize, usize, usize, usize) {
    if cw == 0 || ch == 0 || fw == 0 || fh == 0 {
        return (0, 0, 0, 0);
    }
    let (dw, dh) = if cw * fh <= ch * fw { (cw, (cw * fh / fw).max(1)) } else { ((ch * fw / fh).max(1), ch) };
    ((cw - dw) / 2, (ch - dh) / 2, dw, dh)
}

/// Window-relative point to remote screen coordinates.
fn to_remote(px: i32, py: i32, dest: (usize, usize, usize, usize), fw: usize, fh: usize) -> (u16, u16) {
    let (dx, dy, dw, dh) = (dest.0 as i64, dest.1 as i64, dest.2.max(1) as i64, dest.3.max(1) as i64);
    let (fw, fh) = (fw.max(1) as i64, fh.max(1) as i64);
    let rx = ((px as i64 - dx) * fw / dw).clamp(0, fw - 1);
    let ry = ((py as i64 - dy) * fh / dh).clamp(0, fh - 1);
    (rx.min(u16::MAX as i64) as u16, ry.min(u16::MAX as i64) as u16)
}

/// Where the scaled image lives: an MIT-SHM segment the server reads directly, or our memory
/// uploaded with PutImage.
enum Canvas {
    Shm(ShmSegment),
    Mem(LockedBuf),
}

impl Canvas {
    fn pixels(&mut self) -> &mut [u8] {
        match self {
            Canvas::Shm(s) => s.as_mut_slice(),
            Canvas::Mem(m) => m.as_mut_slice(),
        }
    }
}

struct Atoms {
    wm_protocols: u32,
    wm_delete: u32,
    net_wm_state: u32,
    fullscreen: u32,
    utf8: u32,
    net_wm_name: u32,
    xdnd: XdndAtoms,
}

/// The atoms of drag and drop (XDND).
struct XdndAtoms {
    aware: u32,
    enter: u32,
    position: u32,
    status: u32,
    leave: u32,
    drop: u32,
    finished: u32,
    selection: u32,
    type_list: u32,
    action_copy: u32,
    uri_list: u32,
    /// Where the dropped list is delivered.
    property: u32,
}

/// The XDND version this window speaks.
const XDND_VERSION: u32 = 5;

/// A drag over the window.
#[derive(Clone, Copy)]
struct Drag {
    source: u32,
    /// The drag offers a `text/uri-list`.
    files: bool,
}

/// Text drawn over the picture: the font's widest character, ascent and descent, and the
/// graphics context that draws it.
struct TextFont {
    gc: u32,
    width: u16,
    ascent: u16,
    descent: u16,
}

/// Sets the window's title, as UTF-8 and in Latin-1 for window managers that know only that.
fn set_title(conn: &mut Conn, atoms: &Atoms, win: u32, title: &str) -> Result<()> {
    let latin1: Vec<u8> = title.chars().map(|c| if (c as u32) < 256 { c as u8 } else { b'?' }).collect();
    conn.change_property(win, x11::ATOM_WM_NAME, x11::ATOM_STRING, 8, &latin1)?;
    conn.change_property(win, atoms.net_wm_name, atoms.utf8, 8, title.as_bytes())
}

/// The window and everything needed to draw into it.
struct View {
    conn: Conn,
    win: u32,
    gc: u32,
    atoms: Atoms,
    /// Window size.
    size: (usize, usize),
    /// Remote size the canvas was scaled from, and the letterboxed destination.
    remote: (usize, usize),
    dest: (usize, usize, usize, usize),
    shm: Option<Ext>,
    canvas: Option<Canvas>,
    /// A ShmPutImage may still be reading the canvas.
    put_pending: bool,
    strip: LockedBuf,
    font: Option<u32>,
    cursors: Vec<(Cursor, u32)>,
    has_wm: bool,
    fullscreen: bool,
    saved_geometry: Option<(i16, i16, u16, u16)>,
    want_grab: bool,
    /// The window has the input focus as far as FocusIn/FocusOut tell. A window manager
    /// focuses it after mapping it; without one keys follow the pointer and no FocusIn may
    /// ever come, so it starts out true. Under a window manager a focus that reaches it only
    /// through the pointer does not count (`gains_focus`). The keyboard is grabbed only while
    /// this holds: a grab kept after the focus moved would send what is typed into another
    /// local window to the remote.
    focused: bool,
    /// The title from the host's name; a note follows it.
    title: String,
    /// The note shown (`Notes`), and the window area it covers.
    note: Option<String>,
    note_area: (u16, u16),
    /// `None` until a note is first drawn; `Some(None)` where the server has no "fixed" font
    /// (notes then show in the title only).
    text: Option<Option<TextFont>>,
}

impl View {
    fn create(mut conn: Conn, title: &str, rw: usize, rh: usize, fullscreen: bool) -> Result<View> {
        let root = conn.root();
        let screen = conn.get_geometry(root)?;
        let (sw, sh) = (screen.width as f64, screen.height as f64);
        let scale = (sw * 0.9 / rw as f64).min(sh * 0.9 / rh as f64).min(1.0);
        let cw = ((rw as f64 * scale) as u16).max(160);
        let ch = ((rh as f64 * scale) as u16).max(120);
        let (x, y) = (((sw as i32 - cw as i32) / 2).max(0) as i16, ((sh as i32 - ch as i32) / 2).max(0) as i16);
        let mask = x11::KEY_PRESS_MASK
            | x11::KEY_RELEASE_MASK
            | x11::BUTTON_PRESS_MASK
            | x11::BUTTON_RELEASE_MASK
            | x11::POINTER_MOTION_MASK
            | x11::EXPOSURE_MASK
            | x11::STRUCTURE_NOTIFY_MASK
            | x11::FOCUS_CHANGE_MASK;
        let black = conn.setup.black;
        let win = conn.create_window(root, x, y, cw, ch, 1, x11::CW_BACK_PIXEL | x11::CW_EVENT_MASK, &[black, mask])?;
        let utf8 = conn.atom("UTF8_STRING")?;
        let net_wm_name = conn.atom("_NET_WM_NAME")?;
        let xdnd = XdndAtoms {
            aware: conn.atom("XdndAware")?,
            enter: conn.atom("XdndEnter")?,
            position: conn.atom("XdndPosition")?,
            status: conn.atom("XdndStatus")?,
            leave: conn.atom("XdndLeave")?,
            drop: conn.atom("XdndDrop")?,
            finished: conn.atom("XdndFinished")?,
            selection: conn.atom("XdndSelection")?,
            type_list: conn.atom("XdndTypeList")?,
            action_copy: conn.atom("XdndActionCopy")?,
            uri_list: conn.atom("text/uri-list")?,
            property: conn.atom("SAFE_RDP_DROP")?,
        };
        let atoms = Atoms {
            wm_protocols: conn.atom("WM_PROTOCOLS")?,
            wm_delete: conn.atom("WM_DELETE_WINDOW")?,
            net_wm_state: conn.atom("_NET_WM_STATE")?,
            fullscreen: conn.atom("_NET_WM_STATE_FULLSCREEN")?,
            utf8,
            net_wm_name,
            xdnd,
        };
        set_title(&mut conn, &atoms, win, title)?;
        conn.change_property(win, x11::ATOM_WM_CLASS, x11::ATOM_STRING, 8, b"safe-rdp\0safe-rdp\0")?;
        conn.change_property(win, atoms.wm_protocols, x11::ATOM_ATOM, 32, &atoms.wm_delete.to_le_bytes())?;
        // Files can be dropped here (whether they are taken depends on the connection).
        conn.change_property(win, atoms.xdnd.aware, x11::ATOM_ATOM, 32, &XDND_VERSION.to_le_bytes())?;
        let has_wm = wm_running(&mut conn)?;
        let gc = conn.create_gc(win, black)?;
        let shm = if conn.setup.format.is_bgrx() { conn.shm().unwrap_or(None) } else { None };
        let mut v = View {
            conn,
            win,
            gc,
            atoms,
            size: (cw as usize, ch as usize),
            remote: (0, 0),
            dest: (0, 0, 0, 0),
            shm,
            canvas: None,
            put_pending: false,
            strip: LockedBuf::new(0),
            font: None,
            cursors: Vec::new(),
            has_wm,
            fullscreen: false,
            saved_geometry: None,
            want_grab: false,
            focused: !has_wm,
            title: title.to_string(),
            note: None,
            note_area: (0, 0),
            text: None,
        };
        if fullscreen {
            if has_wm {
                // Ask the window manager to map us full screen right away.
                let state = v.atoms.net_wm_state;
                let fs = v.atoms.fullscreen.to_le_bytes();
                v.conn.change_property(win, state, x11::ATOM_ATOM, 32, &fs)?;
                v.fullscreen = true;
                v.want_grab = true;
            } else {
                v.toggle_fullscreen()?;
            }
        }
        v.conn.map_window(win)?;
        Ok(v)
    }

    /// Recomputes the destination rectangle and (re)allocates the canvas when the window or
    /// remote size changed. Returns true if everything must be redrawn.
    fn layout(&mut self, fw: usize, fh: usize) -> Result<bool> {
        let dest = dest_rect(self.size.0, self.size.1, fw, fh);
        if dest == self.dest && (fw, fh) == self.remote && self.canvas.is_some() {
            return Ok(false);
        }
        let resized = (dest.2, dest.3) != (self.dest.2, self.dest.3) || self.canvas.is_none();
        self.dest = dest;
        self.remote = (fw, fh);
        if resized {
            self.wait_put()?;
            let len = dest.2 * dest.3 * 4;
            if let Some(Canvas::Shm(old)) = self.canvas.take()
                && let Some(ext) = self.shm
            {
                old.detach(&mut self.conn, ext);
            }
            self.canvas = Some(match self.shm.map(|ext| ShmSegment::new(&mut self.conn, ext, len.max(4))) {
                Some(Ok(seg)) => Canvas::Shm(seg),
                Some(Err(e)) => {
                    log!("MIT-SHM unavailable ({e}); drawing over the X socket");
                    self.shm = None;
                    Canvas::Mem(LockedBuf::new(len))
                }
                None => Canvas::Mem(LockedBuf::new(len)),
            });
        }
        Ok(true)
    }

    /// Waits until the server has finished reading the SHM canvas.
    fn wait_put(&mut self) -> Result<()> {
        if std::mem::take(&mut self.put_pending) {
            self.conn.sync()?;
        }
        Ok(())
    }

    fn clear_borders(&mut self) -> Result<()> {
        let (cw, ch) = self.size;
        let (x, y, w, h) = self.dest;
        let w16 = |v: usize| v.min(u16::MAX as usize) as u16;
        let rects = [(0, 0, cw, y), (0, y + h, cw, ch.saturating_sub(y + h)), (0, y, x, h), (x + w, y, cw.saturating_sub(x + w), h)];
        for (rx, ry, rw, rh) in rects {
            self.conn.clear_area(self.win, rx as i16, ry as i16, w16(rw), w16(rh))?;
        }
        Ok(())
    }

    /// Rescales the canvas region `r` (canvas coordinates) from the framebuffer.
    fn rescale(&mut self, fb: &Framebuffer, r: (usize, usize, usize, usize)) -> Result<()> {
        self.wait_put()?;
        let (dw, dh) = (self.dest.2, self.dest.3);
        if let Some(c) = &mut self.canvas
            && fb.px.len() == fb.w * fb.h * 4
        {
            scale_region(fb.px.as_slice(), fb.w, fb.h, c.pixels(), dw, dh, r);
        }
        Ok(())
    }

    /// Sends the canvas region `r` (canvas coordinates) to the window.
    fn put(&mut self, (x0, y0, x1, y1): (usize, usize, usize, usize)) -> Result<()> {
        let (dx, dy, dw, dh) = self.dest;
        let (x1, y1) = (x1.min(dw), y1.min(dh));
        if x0 >= x1 || y0 >= y1 {
            return Ok(());
        }
        let (w, h) = (x1 - x0, y1 - y0);
        let (win, gc) = (self.win, self.gc);
        match &mut self.canvas {
            Some(Canvas::Shm(seg)) => {
                let ext = self.shm.ok_or("no MIT-SHM")?;
                let total = (dw as u16, dh as u16);
                let src = (x0 as u16, y0 as u16, w as u16, h as u16);
                self.conn.shm_put_image(ext, win, gc, total, src, ((dx + x0) as i16, (dy + y0) as i16), seg.seg)?;
                self.put_pending = true;
            }
            Some(Canvas::Mem(px)) => {
                let fmt = self.conn.setup.format;
                let stride = fmt.row_bytes(w);
                // Strips that fit one request and stay below 1 MiB.
                let fit = self.conn.max_request_bytes().saturating_sub(32).min(1 << 20) / stride.max(1);
                let rows = fit.clamp(1, h);
                if self.strip.len() < rows * stride {
                    self.strip = LockedBuf::new(rows * stride);
                }
                let mut row = y0;
                while row < y1 {
                    let n = rows.min(y1 - row);
                    let strip = self.strip.as_mut_slice();
                    for i in 0..n {
                        let src = &px.as_slice()[((row + i) * dw + x0) * 4..((row + i) * dw + x1) * 4];
                        let out = &mut strip[i * stride..(i + 1) * stride];
                        if fmt.is_bgrx() {
                            out[..w * 4].copy_from_slice(src);
                        } else {
                            fmt.pack_bgra_row(src, out);
                        }
                    }
                    let data = &self.strip.as_slice()[..n * stride];
                    self.conn.put_image(win, gc, w as u16, n as u16, (dx + x0) as i16, (dy + row) as i16, data)?;
                    row += n;
                }
            }
            None => {}
        }
        Ok(())
    }

    /// Brings the window up to date with the framebuffer.
    fn present(&mut self, shared: &Shared) -> Result<()> {
        let mut fb = shared.ui_fb();
        let resized = std::mem::take(&mut fb.resized);
        let full = self.layout(fb.w, fb.h)? || resized;
        let dirty = fb.dirty.take();
        let (_, _, dw, dh) = self.dest;
        let region = if full {
            Some((0, 0, dw, dh))
        } else {
            dirty.map(|r| {
                // Canvas pixels whose source spans touch the dirty rectangle, plus one for rounding.
                let x0 = (r.x * dw / fb.w).saturating_sub(1);
                let y0 = (r.y * dh / fb.h).saturating_sub(1);
                let x1 = ((r.x + r.w) * dw).div_ceil(fb.w) + 1;
                let y1 = ((r.y + r.h) * dh).div_ceil(fb.h) + 1;
                (x0, y0, x1.min(dw), y1.min(dh))
            })
        };
        let Some(region) = region else { return Ok(()) };
        self.rescale(&fb, region)?;
        drop(fb);
        if full {
            self.clear_borders()?;
        }
        self.put(region)?;
        self.draw_note()
    }

    /// Redraws a window area from the canvas (after Expose).
    fn expose(&mut self, (x0, y0, x1, y1): (usize, usize, usize, usize)) -> Result<()> {
        self.clear_borders()?;
        let (dx, dy, _, _) = self.dest;
        self.put((x0.saturating_sub(dx), y0.saturating_sub(dy), x1.saturating_sub(dx), y1.saturating_sub(dy)))?;
        self.draw_note()
    }

    /// Shows `note` after the title and over the picture's top left corner (or nothing).
    fn set_note(&mut self, note: Option<String>) -> Result<()> {
        let title = match &note {
            Some(n) => format!("{} - {n}", self.title),
            None => self.title.clone(),
        };
        set_title(&mut self.conn, &self.atoms, self.win, &title)?;
        let (w, h) = std::mem::take(&mut self.note_area);
        self.note = note;
        if w > 0 && h > 0 {
            // What the old note covered comes back from the canvas.
            self.conn.clear_area(self.win, 0, 0, w, h)?;
            self.expose((0, 0, w as usize, h as usize))?;
        } else {
            self.draw_note()?;
        }
        Ok(())
    }

    /// Draws the note over the picture: in full screen the title is not seen.
    fn draw_note(&mut self) -> Result<()> {
        let Some(note) = &self.note else { return Ok(()) };
        if self.text.is_none() {
            let font = self.conn.open_font("fixed")?;
            self.text = Some(match self.conn.query_font(font)? {
                Some((width, ascent, descent)) if width > 0 => {
                    let gc = self.conn.create_text_gc(self.win, self.conn.setup.white, self.conn.setup.black, font)?;
                    Some(TextFont { gc, width, ascent, descent })
                }
                _ => None,
            });
        }
        let Some(Some(f)) = &self.text else { return Ok(()) };
        // The core font's own encoding, Latin-1 (others become '?'), and what fits one request.
        let line: Vec<u8> = note.chars().take(200).map(|c| if (c as u32) < 256 && !c.is_control() { c as u8 } else { b'?' }).collect();
        let pad = 6u16;
        let w = (line.len() as u16).saturating_mul(f.width).saturating_add(2 * pad).min(self.size.0.min(u16::MAX as usize) as u16);
        let h = f.ascent + f.descent + 2 * 3;
        let (gc, ascent) = (f.gc, f.ascent);
        self.conn.fill_rectangle(self.win, self.gc, 0, 0, w, h)?;
        self.conn.image_text8(self.win, gc, pad as i16, (3 + ascent) as i16, &line)?;
        self.note_area = (w, h);
        Ok(())
    }

    fn set_cursor(&mut self, c: Cursor) -> Result<()> {
        let id = match self.cursors.iter().find(|(k, _)| *k == c) {
            Some(&(_, id)) => id,
            None => {
                let id = match (c, cursor_glyph(c)) {
                    (Cursor::Hidden, _) => self.conn.create_blank_cursor(self.win)?,
                    (_, None) => x11::NONE,
                    (_, Some(glyph)) => {
                        let font = match self.font {
                            Some(f) => f,
                            None => *self.font.insert(self.conn.open_font("cursor")?),
                        };
                        self.conn.create_glyph_cursor(font, glyph)?
                    }
                };
                self.cursors.push((c, id));
                id
            }
        };
        self.conn.change_window_attributes(self.win, x11::CW_CURSOR, &[id])
    }

    fn toggle_fullscreen(&mut self) -> Result<()> {
        let on = !self.fullscreen;
        let win = self.win;
        if self.has_wm {
            let mut ev = [0u8; 32];
            ev[0] = 33; // ClientMessage
            ev[1] = 32;
            ev[4..8].copy_from_slice(&win.to_le_bytes());
            ev[8..12].copy_from_slice(&self.atoms.net_wm_state.to_le_bytes());
            for (i, v) in [on as u32, self.atoms.fullscreen, 0, 1, 0].iter().enumerate() {
                ev[12 + 4 * i..16 + 4 * i].copy_from_slice(&v.to_le_bytes());
            }
            let root = self.conn.root();
            self.conn.send_event(root, x11::SUBSTRUCTURE_REDIRECT_MASK | x11::SUBSTRUCTURE_NOTIFY_MASK, &ev)?;
        } else if on {
            // No window manager: cover the screen ourselves.
            let g = self.conn.get_geometry(win)?;
            self.saved_geometry = Some((g.x, g.y, g.width, g.height));
            let root = self.conn.get_geometry(self.conn.root())?;
            let mask = x11::CONFIG_X | x11::CONFIG_Y | x11::CONFIG_WIDTH | x11::CONFIG_HEIGHT | x11::CONFIG_STACK_MODE;
            self.conn.configure_window(win, mask, &[0, 0, root.width as u32, root.height as u32, 0])?;
        } else if let Some((x, y, w, h)) = self.saved_geometry.take() {
            let mask = x11::CONFIG_X | x11::CONFIG_Y | x11::CONFIG_WIDTH | x11::CONFIG_HEIGHT;
            self.conn.configure_window(win, mask, &[x as i32 as u32, y as i32 as u32, w as u32, h as u32])?;
        }
        self.fullscreen = on;
        self.want_grab = on;
        if on { self.try_grab() } else { self.conn.ungrab_keyboard() }
    }

    /// Grabs the keyboard while full screen (retried until the window is viewable and has the
    /// focus).
    fn try_grab(&mut self) -> Result<()> {
        if self.want_grab && self.focused && self.conn.grab_keyboard(self.win)? {
            self.want_grab = false;
        }
        Ok(())
    }

    /// The focus went to another window (one on another monitor, a dialog): the keyboard goes
    /// with it, also in full screen, until the focus is back.
    fn focus_lost(&mut self) -> Result<()> {
        self.focused = false;
        if self.fullscreen {
            self.want_grab = true;
            self.conn.ungrab_keyboard()?;
        }
        Ok(())
    }

    fn focus_gained(&mut self) -> Result<()> {
        self.focused = true;
        self.try_grab()
    }
}

/// Keyboard, mouse and window-event handling on top of the view.
struct Ui {
    view: View,
    shared: Arc<Shared>,
    /// View only by the user's choice (`view_only` adds the host's).
    own_view_only: bool,
    /// `Shared::connections` as last seen.
    connection: u32,
    drag: Option<Drag>,
    /// A drop whose file list was asked for: the source to tell when it arrives.
    dropping: Option<u32>,
    /// Dropped files waiting for Enter, and since when.
    pending: Option<(Vec<PathBuf>, Instant)>,
    /// Local Ctrl/Alt keys held (evdev codes).
    mods: HashSet<u16>,
    /// Hotkey keys whose release must not reach the host either.
    swallowed: HashSet<u16>,
    /// Keys pressed on the host: their repeats and release go there, whatever is held since.
    sent: HashSet<u16>,
    /// X keycodes whose keysym is Hangul / Hangul_Hanja on this keyboard layout.
    korean: Vec<(u8, u16)>,
    buttons: u16,
    last_move: Option<(u16, u16)>,
    expose: Option<(usize, usize, usize, usize)>,
    closed: Option<String>,
}

impl Ui {
    fn new(view: View, shared: Arc<Shared>, view_only: bool) -> Result<Ui> {
        let mut ui = Ui {
            view,
            shared,
            own_view_only: view_only,
            connection: 0,
            drag: None,
            dropping: None,
            pending: None,
            mods: HashSet::new(),
            swallowed: HashSet::new(),
            sent: HashSet::new(),
            korean: Vec::new(),
            buttons: 0,
            last_move: None,
            expose: None,
            closed: None,
        };
        if !ui.view.conn.detectable_autorepeat().unwrap_or(false) {
            log!("warning: key auto-repeat will reach the host as separate presses");
        }
        ui.load_keymap()?;
        Ok(ui)
    }

    fn send(&self, m: ClientMsg) {
        self.shared.send(m);
    }

    /// View only, by the user's choice or the host's (`F_VIEW_ONLY`).
    fn view_only(&self) -> bool {
        self.own_view_only || self.shared.flags() & F_VIEW_ONLY != 0
    }

    /// Files may go both ways: the host offers it, and this session changes things there.
    fn files_allowed(&self) -> bool {
        self.shared.flags() & F_FILES != 0 && !self.view_only()
    }

    /// Changes a host setting, for the next hello too; the host confirms it with a `State`.
    fn set(&mut self, key: u8, value: u32) {
        {
            let mut o = self.shared.opts.lock().unwrap();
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

    fn hotkey(&mut self, h: Hotkey) -> Result<()> {
        let (flags, shared) = (self.shared.flags(), self.shared.clone());
        let toast = |t: String| shared.toast(t);
        match h {
            Hotkey::FullScreen => return self.view.toggle_fullscreen(),
            // Meant for another window, like the keys typed there.
            _ if self.typed_elsewhere() => {}
            Hotkey::Sas if flags & F_SAS != 0 && !self.view_only() => self.send(ClientMsg::Sas),
            Hotkey::Sas => log!("Ctrl+Alt+Del forwarding is not enabled on the host"),
            // Only for a monitor the host has (`local_hotkey`).
            Hotkey::Monitor(m) => {
                toast(format!("showing {}", monitor_name(m)));
                self.set(SET_MONITOR, m as u32);
            }
            Hotkey::GetFiles if self.files_allowed() => {
                self.shared.pull.lock().unwrap().request(self.shared.ms());
                toast("asking the host for the files copied there...".into());
                self.send(ClientMsg::FilePull);
            }
            Hotkey::GetFiles => toast("this session cannot transfer files".into()),
            Hotkey::Sound if flags & F_AUDIO != 0 => {
                let on = !self.shared.opts.lock().unwrap().audio;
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
                let on = !self.shared.opts.lock().unwrap().privacy;
                toast(format!("privacy mode {}", if on { "on" } else { "off" }));
                self.set(SET_PRIVACY, on as u32);
            }
            Hotkey::Privacy => toast("the host does not offer privacy mode to this session".into()),
        }
        Ok(())
    }

    /// Finds the keys the local layout uses for Hangul and Hanja (often Right Alt / Right Ctrl).
    fn load_keymap(&mut self) -> Result<()> {
        let (min, max) = (self.view.conn.setup.min_keycode, self.view.conn.setup.max_keycode);
        let count = (max.saturating_sub(min) as u16 + 1).min(255) as u8;
        let (per, syms) = self.view.conn.keyboard_mapping(min, count)?;
        self.korean.clear();
        for (i, row) in syms.chunks(per.max(1)).enumerate() {
            let vk = match row.iter().take(2).find(|&&s| s == XK_HANGUL || s == XK_HANGUL_HANJA) {
                Some(&XK_HANGUL) => keymap::VK_HANGUL,
                Some(_) => keymap::VK_HANJA,
                None => continue,
            };
            self.korean.push((min.saturating_add(i as u8), vk));
        }
        Ok(())
    }

    /// Whether a key now was typed for another window: in full screen after the focus moved,
    /// the grab still catches keys until the server has let the keyboard go. They are never
    /// forwarded; the full-screen hotkey still works.
    fn typed_elsewhere(&self) -> bool {
        self.view.fullscreen && !self.view.focused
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

    fn on_key(&mut self, press: bool, keycode: u8) -> Result<()> {
        let Some(evdev) = (keycode as u16).checked_sub(X_KEYCODE_OFFSET) else { return Ok(()) };
        if matches!(evdev, KEY_LEFTCTRL | KEY_RIGHTCTRL | KEY_LEFTALT | KEY_RIGHTALT | KEY_LEFTMETA | KEY_RIGHTMETA | KEY_LEFTSHIFT | KEY_RIGHTSHIFT) {
            if press {
                self.mods.insert(evdev);
            } else {
                self.mods.remove(&evdev);
            }
        }
        let ctrl = self.mods.contains(&KEY_LEFTCTRL) || self.mods.contains(&KEY_RIGHTCTRL);
        let alt = self.mods.contains(&KEY_LEFTALT) || self.mods.contains(&KEY_RIGHTALT);
        let win = self.mods.contains(&KEY_LEFTMETA) || self.mods.contains(&KEY_RIGHTMETA);
        let shift = self.mods.contains(&KEY_LEFTSHIFT) || self.mods.contains(&KEY_RIGHTSHIFT);
        if !press && self.swallowed.remove(&evdev) {
            return Ok(());
        }
        if press && self.swallowed.contains(&evdev) {
            // An auto-repeat of a key held back (a hotkey's Enter or End held on after Ctrl or
            // Alt was let go, say): its release is held back too.
            return Ok(());
        }
        // A repeat of a key the host has down is no hotkey and does not stay local: held back,
        // its release would be too, and the key would stay down on the host.
        let held = self.sent.contains(&evdev);
        // Ctrl+Alt+Shift+digit and the like are the remote programs' own shortcuts.
        if press && !held && ctrl && alt && !shift && !win
            && let Some(h) = local_hotkey(evdev, self.shared.monitors.load(Ordering::SeqCst))
        {
            self.swallowed.insert(evdev);
            return self.hotkey(h);
        }
        // Dropped files wait for this window's own Enter or Esc, which only the X server sends.
        if self.pending.as_ref().is_some_and(|(_, since)| since.elapsed() >= ASK_FOR) {
            self.pending = None;
        }
        if press && !held && self.pending.is_some() && !(ctrl || alt || win || self.typed_elsewhere())
            && let Some(send) = match evdev {
                KEY_ENTER | KEY_KPENTER => Some(true),
                KEY_ESC => Some(false),
                _ => None,
            }
        {
            self.swallowed.insert(evdev);
            self.answer_drop(send);
            return Ok(());
        }
        if self.view_only() {
            return Ok(());
        }
        if self.typed_elsewhere() && (press || !held) {
            // Its release is held back too, if it comes before the focus is back (but not that
            // of a key the host has down).
            if press && !held {
                self.swallowed.insert(evdev);
            }
            return Ok(());
        }
        if press && !held && win && !self.view.fullscreen {
            // In a window the Super key and what is typed while it is held stay local, as the
            // Windows viewer keeps Win and Win+key there.
            self.swallowed.insert(evdev);
            return Ok(());
        }
        let wire = match self.korean.iter().find(|(k, _)| *k == keycode) {
            Some(&(_, vk)) => Some((vk, 0, false)),
            None => keymap::from_evdev(evdev),
        };
        let Some((vk, scan, extended)) = wire else { return Ok(()) };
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
        Ok(())
    }

    fn remote_point(&self, x: i16, y: i16) -> (u16, u16) {
        let (fw, fh) = self.view.remote;
        to_remote(x as i32, y as i32, self.view.dest, fw, fh)
    }

    fn on_button(&mut self, press: bool, button: u8, x: i16, y: i16) {
        if self.view_only() {
            return;
        }
        let wheel = match button {
            4 => Some((120, false)),
            5 => Some((-120, false)),
            6 => Some((-120, true)),
            7 => Some((120, true)),
            _ => None,
        };
        if let Some((delta, horizontal)) = wheel {
            if press {
                self.send(ClientMsg::Wheel { delta, horizontal });
            }
            return;
        }
        let b = match button {
            1 => BTN_LEFT,
            2 => BTN_MIDDLE,
            3 => BTN_RIGHT,
            8 => BTN_X1,
            9 => BTN_X2,
            _ => return,
        };
        let (rx, ry) = self.remote_point(x, y);
        self.send(ClientMsg::MouseMove { x: rx, y: ry });
        self.last_move = Some((rx, ry));
        let bit = 1u16 << b;
        let held = self.buttons & bit != 0;
        if press == held {
            return;
        }
        self.buttons ^= bit;
        self.send(ClientMsg::MouseButton { button: b, down: press });
    }

    fn on_event(&mut self, ev: Event, next: Option<&Event>) -> Result<()> {
        match ev {
            Event::Key { press: false, keycode, time, .. }
                if matches!(next, Some(Event::Key { press: true, keycode: k, time: t, .. }) if *k == keycode && *t == time) =>
            {
                // Auto-repeat without XKB: drop the synthetic release, keep the press.
            }
            Event::Key { press, keycode, .. } => self.on_key(press, keycode)?,
            Event::Button { press, button, x, y } => self.on_button(press, button, x, y),
            Event::Motion { x, y } if !self.view_only() && !matches!(next, Some(Event::Motion { .. })) => {
                let p = self.remote_point(x, y);
                if self.last_move != Some(p) {
                    self.last_move = Some(p);
                    self.send(ClientMsg::MouseMove { x: p.0, y: p.1 });
                }
            }
            Event::Focus { focus_in: false, detail, mode } => {
                if keys_released_elsewhere(detail, mode) {
                    self.release_all();
                }
                if focus_moved_away(detail, mode) {
                    self.view.focus_lost()?;
                }
            }
            Event::Focus { focus_in: true, detail, mode } => {
                if gains_focus(detail, mode, self.view.has_wm) {
                    if !self.view.focused {
                        // Keys seen while the focus was elsewhere were released there.
                        self.mods.clear();
                        self.swallowed.clear();
                    }
                    self.view.focus_gained()?;
                } else {
                    // A grab or ungrab, or a focus that only follows the pointer, which bring
                    // no focus: only retry a grab that failed while another client held the
                    // keyboard.
                    self.view.try_grab()?;
                }
            }
            Event::Expose { x, y, width, height, count } => {
                let r = (x as usize, y as usize, x as usize + width as usize, y as usize + height as usize);
                self.expose = Some(match self.expose {
                    None => r,
                    Some(e) => (e.0.min(r.0), e.1.min(r.1), e.2.max(r.2), e.3.max(r.3)),
                });
                if count == 0
                    && let Some(r) = self.expose.take()
                {
                    self.view.expose(r)?;
                }
            }
            Event::Configure { window, width, height } if window == self.view.win => {
                self.view.size = (width as usize, height as usize);
                self.view.try_grab()?;
            }
            Event::Map { window } if window == self.view.win => self.view.try_grab()?,
            Event::ClientMessage { kind, format: 32, data, .. }
                if kind == self.view.atoms.wm_protocols
                    && u32::from_le_bytes(data[..4].try_into().unwrap()) == self.view.atoms.wm_delete =>
            {
                self.closed = Some("closed".into());
            }
            Event::ClientMessage { window, kind, format: 32, data } if window == self.view.win => self.on_xdnd(kind, &data)?,
            Event::SelectionNotify { requestor, selection, property, .. }
                if requestor == self.view.win && selection == self.view.atoms.xdnd.selection =>
            {
                self.dropped(property)?
            }
            Event::Mapping { request: 1, .. } => self.load_keymap()?,
            _ => {}
        }
        Ok(())
    }

    /// Drag and drop (XDND): files dragged from a file manager are offered to the host. Any
    /// program on the display can send these messages, as it can type into other windows with
    /// XTEST: X11 trusts its clients alike.
    fn on_xdnd(&mut self, kind: u32, data: &[u8; 20]) -> Result<()> {
        let a = &self.view.atoms.xdnd;
        let l = |i: usize| u32::from_le_bytes(data[4 * i..4 * i + 4].try_into().unwrap());
        let (source, win) = (l(0), self.view.win);
        if kind == a.enter {
            let (more, offered) = (l(1) & 1 != 0, [l(2), l(3), l(4)]);
            let uri_list = a.uri_list;
            let files = offered.contains(&uri_list)
                || (more
                    && self.view.conn.try_get_property(source, a.type_list, x11::ATOM_ATOM, 4 * 64, false)?.is_ok_and(|p| {
                        p.value.as_chunks::<4>().0.iter().any(|t| u32::from_le_bytes(*t) == uri_list)
                    }));
            self.drag = Some(Drag { source, files });
        } else if kind == a.position {
            let accept = self.drag.is_some_and(|d| d.source == source && d.files) && self.files_allowed();
            let (status, copy) = (a.status, a.action_copy);
            // Positions wanted everywhere (bit 1), the copy accepted or nothing (bit 0).
            self.xdnd_send(source, status, [win, 2 | accept as u32, 0, 0, if accept { copy } else { x11::NONE }])?;
        } else if kind == a.leave {
            self.drag = None;
        } else if kind == a.drop {
            let (selection, uri_list, property) = (a.selection, a.uri_list, a.property);
            let accept = self.drag.take().is_some_and(|d| d.source == source && d.files)
                && self.files_allowed()
                // One drop at a time, and its list only from the window that owns the drag.
                && self.dropping.is_none()
                && self.view.conn.get_selection_owner(selection)? == source;
            if accept {
                // Nothing left over in the property could pass for the list.
                self.view.conn.delete_property(win, property)?;
                self.view.conn.convert_selection(win, selection, uri_list, property, l(2))?;
                self.dropping = Some(source);
            } else {
                let finished = a.finished;
                self.xdnd_send(source, finished, [win, 0, 0, 0, 0])?;
                if !self.files_allowed() {
                    self.shared.toast("this session cannot transfer files".into());
                }
            }
        }
        Ok(())
    }

    /// The dropped file list arrived in `property` (`NONE`: the source could not give it).
    fn dropped(&mut self, property: u32) -> Result<()> {
        let Some(source) = self.dropping.take() else { return Ok(()) };
        let (win, a) = (self.view.win, &self.view.atoms.xdnd);
        let (finished, copy, uri_list, prop) = (a.finished, a.action_copy, a.uri_list, a.property);
        // Only the answer in our own property (`NONE`: the source could not give it).
        let list = if property != prop {
            None
        } else {
            let p = self.view.conn.get_property(win, prop, x11::ANY_PROPERTY_TYPE, MAX_DROP_LIST, true)?;
            if p.bytes_after > 0 {
                self.view.conn.delete_property(win, prop)?;
            }
            (p.kind == uri_list && p.bytes_after == 0).then_some(p.value)
        };
        let ok = list.is_some();
        self.xdnd_send(source, finished, [win, ok as u32, if ok { copy } else { x11::NONE }, 0, 0])?;
        let Some(list) = list else {
            self.shared.toast("the dropped files could not be read (too many at once?)".into());
            return Ok(());
        };
        let (mut paths, refused) = dropped_files(&list);
        if refused > 0 {
            self.shared.toast(format!("{refused} dropped item(s) are not files on this computer"));
        }
        if paths.is_empty() {
            return Ok(());
        }
        let cut = paths.len() > MAX_BATCH;
        paths.truncate(MAX_BATCH);
        let question = drop_question(&paths, cut);
        let until = Instant::now() + ASK_FOR;
        self.pending = Some((paths, Instant::now()));
        self.shared.notes(|n| n.ask = Some((question, until)));
        Ok(())
    }

    /// Enter (`send`) or Esc pressed while dropped files wait.
    fn answer_drop(&mut self, send: bool) {
        let Some((paths, since)) = self.pending.take() else { return };
        self.shared.notes(|n| n.ask = None);
        if send && since.elapsed() < ASK_FOR {
            queue_upload(&self.shared, paths);
        }
    }

    fn xdnd_send(&mut self, to: u32, kind: u32, data: [u32; 5]) -> Result<()> {
        let mut ev = [0u8; 32];
        ev[0] = 33; // ClientMessage
        ev[1] = 32;
        ev[4..8].copy_from_slice(&to.to_le_bytes());
        ev[8..12].copy_from_slice(&kind.to_le_bytes());
        for (i, v) in data.iter().enumerate() {
            ev[12 + 4 * i..16 + 4 * i].copy_from_slice(&v.to_le_bytes());
        }
        self.view.conn.send_event(to, 0, &ev)
    }

    /// Handles every event received so far.
    fn pump(&mut self) -> Result<()> {
        let mut batch = Vec::new();
        while let Some(e) = self.view.conn.poll_event()? {
            batch.push(e);
        }
        for i in 0..batch.len() {
            self.on_event(batch[i], batch.get(i + 1))?;
        }
        Ok(())
    }

    /// Applies frames, cursor changes, a new connection and notes from the other threads.
    fn sync_remote(&mut self, shared: &Shared) -> Result<()> {
        let connection = shared.connections.load(Ordering::SeqCst);
        if connection != self.connection {
            // A new session on the host: nothing is held down there.
            self.connection = connection;
            self.sent.clear();
            self.buttons = 0;
            self.last_move = None;
        }
        self.view.present(shared)?;
        if shared.cursor_changed.swap(false, Ordering::SeqCst) {
            self.view.set_cursor(Cursor::from_u8(shared.cursor.load(Ordering::SeqCst)))?;
        }
        let note = shared.notes.lock().unwrap().current(Instant::now()).map(str::to_string);
        if note != self.view.note {
            self.view.set_note(note)?;
        }
        Ok(())
    }

    /// Runs until the window is closed or the session ends.
    fn run(&mut self, shared: &Shared, wake: &Wake) -> Result<()> {
        loop {
            self.pump()?;
            if self.closed.is_some() || shared.is_closed() {
                return Ok(());
            }
            self.sync_remote(shared)?;
            if self.view.conn.has_buffered_event() {
                continue;
            }
            // Woken when a toast runs out too.
            let timeout = shared.notes.lock().unwrap().changes_in(Instant::now()).map_or(-1, |d| d.as_millis().min(60_000) as i32 + 1);
            let ready = x11::wait_readable(&[self.view.conn.fd(), wake.fd()], timeout)?;
            if ready[1] {
                wake.drain();
            }
            if ready[0] {
                self.view.conn.read_input()?;
            }
        }
    }
}

/// What to tell the user about local screen capture. Windows keeps the viewer window out of
/// screenshots and recordings unless `--allow-capture` is given; X11 has no such protection,
/// so the user who relies on that default is the one to warn.
fn capture_warning(allow_capture: bool) -> Option<&'static str> {
    (!allow_capture).then_some(
        "warning: X11 cannot keep the viewer window out of screen capture: screenshot, recording and \
         screen-sharing programs on this display can see the remote screen",
    )
}

/// Window title from the host's (untrusted) name.
fn title(host_name: &str, target: &str) -> String {
    let name: String = printable(host_name).chars().take(64).collect();
    if name.is_empty() || name == target { format!("safe-rdp - {target}") } else { format!("safe-rdp - {name} ({target})") }
}

/// Runs connections, and reconnects, until the session ends (`Shared::close`).
fn control(shared: &Shared, target: &str, psk: &Secret<32>, mut conn: Connection, clip: Option<&Clipboard>) {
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

pub fn run(target: &str, mut opts: ViewerOptions, psk: Secret<32>) -> Result<()> {
    // Fail before contacting the host if there is no display.
    let conn = Conn::connect(&Target::from_env()?)?;
    // The same for all of this viewer's connections: a reconnect can take back its own session.
    opts.instance = core::new_instance()?;
    let first = core::connect(target, &opts, &psk)?;
    check_size(first.width, first.height)?;
    let (w, h, flags) = (first.width, first.height, first.flags);
    if let Some(warning) = capture_warning(opts.allow_capture) {
        log!("{warning}");
    }
    let view_only = opts.view_only;
    let (fullscreen, clipboard) = (opts.fullscreen, opts.clipboard);
    let title = title(&first.host_name, target);

    let wake = Wake::new()?;
    let shared = Arc::new(Shared::new(w, h, wake.waker()?));
    // The first Ctrl+Alt+Q goes on from the quality asked for.
    shared.quality.store(opts.quality, Ordering::SeqCst);
    *shared.opts.lock().unwrap() = opts;

    let clip = if clipboard && flags & F_CLIPBOARD != 0 {
        let s = shared.clone();
        // A view-only viewer still gets the host's clipboard, but changes nothing there.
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

    // The key stays with the session thread while reconnects may need it, and is wiped with it.
    let session = {
        let shared = shared.clone();
        let target = target.to_string();
        std::thread::Builder::new().name("session".into()).spawn(move || {
            // A panic (a framebuffer that cannot be allocated, say) ends the session with a
            // reason, rather than leaving the window on the last frame.
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| control(&shared, &target, &psk, first, clip.as_ref())));
            if r.is_err() {
                shared.close("the viewer failed while handling the host's data (out of memory?)".into());
            }
        })?
    };

    let ui = View::create(conn, &title, w, h, fullscreen).and_then(|view| Ui::new(view, shared.clone(), view_only));
    let r = ui.and_then(|mut ui| {
        let r = ui.run(&shared, &wake);
        if let Some(reason) = ui.closed.take() {
            shared.close(reason);
        }
        let _ = ui.view.conn.destroy_window(ui.view.win);
        let _ = ui.view.conn.sync();
        r
    });
    // Ends the connection of the moment too: its reader sees the socket close, its writer the
    // queue.
    shared.close(match &r {
        Err(e) => format!("display error: {e}"),
        Ok(()) => "closed".into(),
    });
    let until = Instant::now() + CLOSE_WAIT;
    while !session.is_finished() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    // Wipe the remote screen contents before returning.
    shared.ui_fb().px = LockedBuf::new(0);
    r?;
    match shared.closed.lock().unwrap().take() {
        Some(reason) if reason != "closed" => Err(reason.into()),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::linux::input::Injector;
    use crate::platform::linux::xvfb::VirtualDisplay;
    use crate::screen::Area;
    use std::time::Instant;

    /// The FocusIn/FocusOut mode of a grab itself.
    const NOTIFY_GRAB: u8 = 1;

    #[test]
    fn hotkeys_and_what_they_do() {
        assert_eq!(hotkey(KEY_ENTER), Some(Hotkey::FullScreen));
        assert_eq!(hotkey(KEY_KPENTER), Some(Hotkey::FullScreen));
        assert_eq!(hotkey(KEY_END), Some(Hotkey::Sas));
        assert_eq!(hotkey(KEY_1), Some(Hotkey::Monitor(0)));
        assert_eq!(hotkey(KEY_9), Some(Hotkey::Monitor(8)));
        assert_eq!(hotkey(KEY_0), Some(Hotkey::Monitor(MONITOR_ALL)));
        assert_eq!(hotkey(KEY_P), Some(Hotkey::GetFiles));
        assert_eq!(hotkey(KEY_S), Some(Hotkey::Sound));
        assert_eq!(hotkey(KEY_Q), Some(Hotkey::Quality));
        assert_eq!(hotkey(KEY_B), Some(Hotkey::Privacy));
        // Other letters and keys reach the host.
        for evdev in [12, 30, 44, KEY_LEFTCTRL, KEY_LEFTALT] {
            assert_eq!(hotkey(evdev), None, "{evdev}");
        }
        assert_eq!(next_quality(QUALITY_LOSSLESS as u8), QUALITY_BALANCED);
        assert_eq!(next_quality(QUALITY_BALANCED as u8), QUALITY_LOW);
        assert_eq!(next_quality(QUALITY_LOW as u8), QUALITY_LOSSLESS);
        // The host's own choice is its default, balanced.
        assert_eq!(next_quality(QUALITY_DEFAULT), QUALITY_LOW);
        assert_eq!(monitor_name(1), "monitor 2");
        assert_eq!(monitor_name(MONITOR_ALL), "all monitors");
    }

    #[test]
    fn host_states_confirm_or_end_what_was_asked_for() {
        let mut o = ViewerOptions { audio: true, ..Default::default() };
        // Confirmed: nothing to say.
        assert_eq!(on_state(&mut o, SET_AUDIO, 1), (None, None));
        assert!(o.audio);
        // Ended by the host.
        assert_eq!(on_state(&mut o, SET_AUDIO, 0), (None, Some("sound off".into())));
        assert!(!o.audio);
        // Started by the host: turned off again, quietly.
        assert_eq!(on_state(&mut o, SET_AUDIO, 1), (Some(ClientMsg::Set { key: SET_AUDIO, value: 0 }), None));
        assert!(!o.audio);
        // Unavailable: said only to who asked.
        assert_eq!(on_state(&mut o, SET_PRIVACY, STATE_UNAVAILABLE), (None, None));
        o.privacy = true;
        let (reply, note) = on_state(&mut o, SET_PRIVACY, STATE_UNAVAILABLE);
        assert!(reply.is_none() && note.is_some_and(|n| n.contains("privacy")));
        assert!(!o.privacy, "not asked again on the next hello");
        // The monitor shown is what the next hello asks for; one other than asked is told.
        assert_eq!(on_state(&mut o, SET_MONITOR, 1), (None, None));
        assert_eq!(o.monitor, 1);
        assert_eq!(on_state(&mut o, SET_MONITOR, 1), (None, None));
        assert_eq!(on_state(&mut o, SET_MONITOR, MONITOR_ALL as u32), (None, Some("showing all monitors".into())));
        assert_eq!(o.monitor, MONITOR_ALL);
        assert_eq!(on_state(&mut o, SET_MONITOR, STATE_UNAVAILABLE), (None, None));
        assert_eq!(o.monitor, MONITOR_ALL);
        assert_eq!(on_state(&mut o, SET_QUALITY, 2), (None, None));
    }

    #[test]
    fn reconnect_notes_are_short_and_plain() {
        assert_eq!(reconnect_note(""), "reconnecting...");
        assert_eq!(reconnect_note("connection reset"), "reconnecting (connection reset)...");
        let n = reconnect_note(&format!("evil\x1b[2J\n{}", "x".repeat(500)));
        assert!(!n.contains('\x1b') && !n.contains('\n') && n.chars().count() < 160, "{n}");
    }

    #[test]
    fn notes_show_the_link_first_and_toasts_for_a_while() {
        let now = Instant::now();
        let mut n = Notes::default();
        assert_eq!(n.current(now), None);
        n.toast = Some(("sound on".into(), now + TOAST));
        assert_eq!(n.current(now), Some("sound on"));
        assert_eq!(n.changes_in(now), Some(TOAST));
        assert_eq!(n.current(now + TOAST), None);
        n.progress = Some("sending a.txt (5 %)".into());
        assert_eq!(n.current(now), Some("sending a.txt (5 %)"));
        // A question shows before progress, until it runs out.
        n.ask = Some(("send a.txt to the host? Enter: send, Esc: do not".into(), now + ASK_FOR));
        assert!(n.current(now).is_some_and(|t| t.starts_with("send a.txt")));
        assert_eq!(n.changes_in(now), Some(TOAST), "the toast runs out first");
        assert_eq!(n.current(now + ASK_FOR), Some("sending a.txt (5 %)"));
        n.link = Some(reconnect_note("timed out"));
        assert_eq!(n.current(now), Some("reconnecting (timed out)..."));
    }

    #[test]
    fn digits_are_hotkeys_only_for_monitors_the_host_has() {
        assert_eq!(local_hotkey(KEY_1, 1), None, "one monitor: typed on the host");
        assert_eq!(local_hotkey(KEY_0, 1), None);
        assert_eq!(local_hotkey(KEY_1, 3), Some(Hotkey::Monitor(0)));
        assert_eq!(local_hotkey(KEY_1 + 2, 3), Some(Hotkey::Monitor(2)));
        assert_eq!(local_hotkey(KEY_1 + 3, 3), None, "no fourth monitor");
        assert_eq!(local_hotkey(KEY_0, 3), Some(Hotkey::Monitor(MONITOR_ALL)));
        // The others do not depend on the monitors.
        assert_eq!(local_hotkey(KEY_P, 1), Some(Hotkey::GetFiles));
        assert_eq!(local_hotkey(KEY_ENTER, 1), Some(Hotkey::FullScreen));
    }

    #[test]
    fn a_drop_asks_first() {
        let paths: Vec<PathBuf> = ["/tmp/a\x1b[2Jb.txt", "/tmp/c", "/tmp/d"].iter().map(PathBuf::from).collect();
        let q = drop_question(&paths, false);
        assert_eq!(q, "send a?[2Jb.txt (+2 more) to the host? Enter: send, Esc: do not");
        assert!(drop_question(&paths[..1], false).starts_with("send a?[2Jb.txt to the host?"));
        assert!(drop_question(&paths, true).contains("the first 1000"));
    }

    #[test]
    fn dropped_uri_lists_name_local_files_only() {
        let list = b"# from a file manager\r\nfile:///home/u/a%20b.txt\r\nfile://localhost/tmp/x\r\nfile:/tmp/y\r\n\
            file://other-pc/home/u/secret\r\nhttps://example.com/f\r\nfile:///tmp/bad%zz\r\nfile:///tmp/nul%00x\r\n\
            file://LOCALHOST/tmp/%C3%A9\r\nfile:relative\r\n\r\n";
        let (paths, refused) = dropped_files(list);
        let want: Vec<PathBuf> = ["/home/u/a b.txt", "/tmp/x", "/tmp/y", "/tmp/é"].iter().map(PathBuf::from).collect();
        assert_eq!(paths, want);
        assert_eq!(refused, 5);
        // Not UTF-8: taken as the bytes it is.
        use std::os::unix::ffi::OsStrExt;
        assert_eq!(file_uri_path(b"file:///tmp/%ff").unwrap().as_os_str().as_bytes(), b"/tmp/\xff");
        assert_eq!(percent_decode(b"%4"), None);
        assert_eq!(percent_decode(b"a%2Fb").unwrap(), b"a/b");
        assert_eq!(dropped_files(b""), (Vec::new(), 0));
    }

    /// Files from the host are taken only after a request, saved complete and checked.
    #[test]
    fn host_files_come_only_when_asked_for() {
        let wake = Wake::new().unwrap();
        let shared = Shared::new(8, 8, wake.waker().unwrap());
        let dir = std::env::temp_dir().join(format!("srdp-viewer-pull-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut d = Downloads { active: HashMap::new(), dir: Some(dir.clone()) };
        let data = b"from the host".to_vec();
        let sha = crate::crypto::sha256(&[&data]);
        // A host that offers no files gets nothing taken, asked or not.
        shared.pull.lock().unwrap().request(shared.ms());
        d.begin(&shared, 1, data.len() as u64, "a.txt");
        assert!(d.active.is_empty());
        shared.flags.store(F_FILES, Ordering::SeqCst);
        // Nobody asked (a fresh session): refused.
        let unasked = Shared::new(8, 8, wake.waker().unwrap());
        unasked.flags.store(F_FILES, Ordering::SeqCst);
        d.begin(&unasked, 2, data.len() as u64, "b.txt");
        assert!(d.active.is_empty());
        // Asked: taken, and saved once complete.
        d.begin(&shared, 3, data.len() as u64, "c.txt");
        d.data(&shared, 3, &data);
        d.end(&shared, 3, &sha);
        assert_eq!(std::fs::read(dir.join("c.txt")).unwrap(), data);
        // Saved under another name, never over the first; a wrong checksum leaves nothing.
        d.begin(&shared, 4, data.len() as u64, "c.txt");
        d.data(&shared, 4, &data);
        d.end(&shared, 4, &[0; 32]);
        // A name that is a path is refused.
        d.begin(&shared, 5, 1, "../evil");
        assert!(d.active.is_empty());
        // Unfinished at the end of the connection: discarded.
        d.begin(&shared, 6, data.len() as u64, "d.txt");
        d.data(&shared, 6, &data[..3]);
        drop(d);
        // A view-only session takes none.
        shared.opts.lock().unwrap().view_only = true;
        let mut d = Downloads { active: HashMap::new(), dir: Some(dir.clone()) };
        d.begin(&shared, 7, 1, "e.txt");
        assert!(d.active.is_empty());
        let mut names: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(names, ["c.txt"]);
    }

    #[test]
    fn file_results_name_the_file_sent() {
        let wake = Wake::new().unwrap();
        let shared = Shared::new(8, 8, wake.waker().unwrap());
        shared.uploads.lock().unwrap().sent.insert(9, "a.txt".into());
        file_result(&shared, 9, false, "disk\x1b full");
        let toast = shared.notes.lock().unwrap().toast.clone().unwrap().0;
        assert_eq!(toast, "the host did not take a.txt: disk? full");
        // An unknown one (or the same twice) says nothing.
        file_result(&shared, 9, true, "x");
        assert_eq!(shared.notes.lock().unwrap().toast.clone().unwrap().0, toast);
    }

    /// Files dragged from another program are sent to the host (only when the session may
    /// send files); Ctrl+Alt+P asks for the host's files and stays local; notes show in the
    /// title and over the picture, and go again.
    #[test]
    #[ignore = "needs Xvfb; run on the Linux test host with --ignored"]
    fn drops_hotkeys_and_notes() {
        let vd = VirtualDisplay::spawn(Some(86), 400, 300, None).unwrap();
        let t = vd.target();
        let view = View::create(Conn::connect(&t).unwrap(), "safe-rdp - drop", 640, 480, false).unwrap();
        let rx = Arc::new(OutQueue::default());
        let shared = linked(rx.clone());
        let mut ui = Ui::new(view, shared.clone(), false).unwrap();
        let target = ui.view.win;
        ui.view.conn.sync().unwrap();

        // A drag source: another client with a window and the XdndSelection.
        let mut src = Conn::connect(&t).unwrap();
        let root = src.root();
        let source = src.create_window(root, 0, 0, 10, 10, 1, 0, &[]).unwrap();
        let atom = |c: &mut Conn, n: &str| c.atom(n).unwrap();
        let (enter, position, drop_, status, finished) =
            (atom(&mut src, "XdndEnter"), atom(&mut src, "XdndPosition"), atom(&mut src, "XdndDrop"), atom(&mut src, "XdndStatus"), atom(&mut src, "XdndFinished"));
        let (selection, uri_list, copy) = (atom(&mut src, "XdndSelection"), atom(&mut src, "text/uri-list"), atom(&mut src, "XdndActionCopy"));
        src.set_selection_owner(source, selection, x11::CURRENT_TIME).unwrap();
        let send = |c: &mut Conn, kind: u32, data: [u32; 5]| {
            let mut ev = [0u8; 32];
            ev[0] = 33;
            ev[1] = 32;
            ev[4..8].copy_from_slice(&target.to_le_bytes());
            ev[8..12].copy_from_slice(&kind.to_le_bytes());
            for (i, v) in data.iter().enumerate() {
                ev[12 + 4 * i..16 + 4 * i].copy_from_slice(&v.to_le_bytes());
            }
            c.send_event(target, 0, &ev).unwrap();
            c.sync().unwrap();
        };
        // The source's next XDND answer, pumping the viewer meanwhile.
        let answer = |ui: &mut Ui, src: &mut Conn, list: &[u8]| -> (u32, [u32; 5]) {
            let mut got = None;
            pump_until(ui, |_| {
                while let Some(e) = src.wait_event(Duration::from_millis(5)).unwrap() {
                    match e {
                        Event::ClientMessage { kind, data, .. } => {
                            let l = |i: usize| u32::from_le_bytes(data[4 * i..4 * i + 4].try_into().unwrap());
                            got = Some((kind, [l(0), l(1), l(2), l(3), l(4)]));
                        }
                        Event::SelectionRequest { time, requestor, selection, target: kind, property } => {
                            src.change_property(requestor, property, kind, 8, list).unwrap();
                            let mut ev = [0u8; 32];
                            ev[0] = 31; // SelectionNotify
                            for (i, v) in [time, requestor, selection, kind, property].iter().enumerate() {
                                ev[4 + 4 * i..8 + 4 * i].copy_from_slice(&v.to_le_bytes());
                            }
                            src.send_event(requestor, 0, &ev).unwrap();
                            src.sync().unwrap();
                        }
                        _ => {}
                    }
                }
                got.is_some()
            });
            got.unwrap()
        };
        let dir = std::env::temp_dir().join(format!("srdp-viewer-drop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("drop me.txt");
        std::fs::write(&file, b"dropped").unwrap();
        let list = format!("file://{}\r\nhttps://example.com/\r\n", file.display().to_string().replace(' ', "%20"));

        // No files in this session: the drop is turned down.
        send(&mut src, enter, [source, XDND_VERSION << 24, uri_list, 0, 0]);
        send(&mut src, position, [source, 0, 0, 0, copy]);
        assert_eq!(answer(&mut ui, &mut src, list.as_bytes()), (status, [target, 2, 0, 0, 0]));
        send(&mut src, drop_, [source, 0, 0, 0, 0]);
        assert_eq!(answer(&mut ui, &mut src, list.as_bytes()), (finished, [target, 0, 0, 0, 0]));
        assert!(drain_messages(&rx).is_empty());

        // With files: accepted, read and finished, then sent once Enter is pressed here (Esc
        // first: nothing).
        shared.flags.store(F_FILES, Ordering::SeqCst);
        ui.view.conn.set_input_focus(ui.view.win).unwrap();
        ui.view.conn.sync().unwrap();
        let mut inj = Injector::on(t.clone());
        let (enter_key, esc_key) = ((0x0d, 0x1c), (0x1b, 0x01));
        let drop_files = |ui: &mut Ui, src: &mut Conn| {
            send(src, enter, [source, XDND_VERSION << 24, uri_list, 0, 0]);
            send(src, position, [source, 0, 0, 0, copy]);
            assert_eq!(answer(ui, src, list.as_bytes()), (status, [target, 3, 0, 0, copy]));
            send(src, drop_, [source, 0, 0, 0, 0]);
            assert_eq!(answer(ui, src, list.as_bytes()), (finished, [target, 1, copy, 0, 0]));
            assert!(ui.pending.is_some());
            assert!(shared.notes.lock().unwrap().ask.as_ref().is_some_and(|(q, _)| q.starts_with("send drop me.txt to the host?")));
        };
        drop_files(&mut ui, &mut src);
        for flags in [0, KEY_UP] {
            inj.handle(&ClientMsg::Key { vk: esc_key.0, scan: esc_key.1, flags });
        }
        pump_until(&mut ui, |ui| ui.pending.is_none());
        std::thread::sleep(Duration::from_millis(100));
        ui.pump().unwrap();
        assert!(drain_messages(&rx).iter().all(|m| !matches!(m, ClientMsg::FileBegin { .. } | ClientMsg::Key { .. })), "Esc: nothing sent, the key neither");
        drop_files(&mut ui, &mut src);
        for flags in [0, KEY_UP] {
            inj.handle(&ClientMsg::Key { vk: enter_key.0, scan: enter_key.1, flags });
        }
        let mut got = Vec::new();
        pump_until(&mut ui, |_| {
            got.extend(drain_messages(&rx));
            got.iter().any(|m| matches!(m, ClientMsg::FileEnd { .. }))
        });
        let sha = crate::crypto::sha256(&[b"dropped"]);
        assert_eq!(
            got,
            [
                ClientMsg::FileBegin { id: 1, size: 7, name: "drop me.txt".into() },
                ClientMsg::FileData { id: 1, data: b"dropped".to_vec() },
                ClientMsg::FileEnd { id: 1, sha256: sha },
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
        // The web link was not taken: said so.
        assert!(shared.notes.lock().unwrap().toast.as_ref().is_some_and(|(t, _)| t.contains("not files on this computer")));

        assert!(!got.iter().any(|m| matches!(m, ClientMsg::Key { .. })), "Enter stayed here: {got:?}");

        // Ctrl+Alt+P asks for the host's files; neither P press nor release reaches the host.
        shared.notes(|n| *n = Notes::default());
        let (ctrl, alt, p) = ((0xa2, 0x1d), (0xa4, 0x38), (0x50, 0x19));
        for ((vk, scan), flags) in [(ctrl, 0), (alt, 0), (p, 0), (p, KEY_UP), (alt, KEY_UP), (ctrl, KEY_UP)] {
            inj.handle(&ClientMsg::Key { vk, scan, flags });
        }
        let mut got = Vec::new();
        pump_until(&mut ui, |_| {
            got.extend(drain_messages(&rx));
            got.iter().filter(|m| matches!(m, ClientMsg::Key { .. })).count() == 4
        });
        assert!(got.contains(&ClientMsg::FilePull), "{got:?}");
        assert!(!got.iter().any(|m| matches!(m, ClientMsg::Key { scan: 0x19, .. })), "{got:?}");
        assert!(shared.pull.lock().unwrap().begin(shared.ms()).is_some(), "files are taken now");

        // The note: in the title and drawn in the corner, then gone.
        let lit = |ui: &mut Ui| {
            let mut px = vec![0u8; 200 * 20 * 4];
            ui.view.conn.get_image(ui.view.win, 0, 0, 200, 20, &mut px).unwrap();
            px.as_chunks::<4>().0.iter().filter(|p| p[..3] != [0, 0, 0]).count()
        };
        ui.sync_remote(&shared).unwrap();
        ui.view.conn.sync().unwrap();
        assert!(ui.view.note.as_deref().is_some_and(|n| n.contains("asking the host")));
        let name = ui.view.atoms.net_wm_name;
        let utf8 = ui.view.atoms.utf8;
        let title = ui.view.conn.get_property(target, name, utf8, 1024, false).unwrap();
        assert!(String::from_utf8_lossy(&title.value).starts_with("safe-rdp - drop - asking the host"), "{:?}", title.value);
        assert!(lit(&mut ui) > 50, "the note is drawn");
        shared.notes(|n| *n = Notes::default());
        ui.sync_remote(&shared).unwrap();
        ui.view.conn.sync().unwrap();
        assert_eq!(lit(&mut ui), 0, "and wiped again");
        let title = ui.view.conn.get_property(target, name, utf8, 1024, false).unwrap();
        assert_eq!(title.value, b"safe-rdp - drop");
    }

    #[test]
    fn scaling() {
        // Identity copies the region only.
        let src: Vec<u8> = (0..4 * 4 * 4).map(|i| i as u8).collect();
        let mut dst = vec![0u8; 64];
        scale_region(&src, 4, 4, &mut dst, 4, 4, (1, 1, 3, 3));
        assert_eq!(dst[(4 + 1) * 4..(4 + 3) * 4], src[(4 + 1) * 4..(4 + 3) * 4]);
        assert_eq!(dst[..16], [0; 16]);

        // 2x shrink averages 2x2 blocks.
        let mut src = vec![0u8; 4 * 2 * 4];
        for (i, px) in src.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let v = if i % 4 < 2 { [0, 100, 200, 0] } else { [10, 20, 30, 0] };
            px.copy_from_slice(&v);
        }
        src[0] = 4; // one sample differs: (4+0+0+0)/4 = 1
        let mut dst = vec![0u8; 2 * 4];
        scale_region(&src, 4, 2, &mut dst, 2, 1, (0, 0, 2, 1));
        assert_eq!(dst, [1, 100, 200, 255, 10, 20, 30, 255]);

        // Enlarging repeats pixels.
        let src = [1, 2, 3, 0, 4, 5, 6, 0];
        let mut dst = vec![0u8; 4 * 4];
        scale_region(&src, 2, 1, &mut dst, 4, 1, (0, 0, 4, 1));
        assert_eq!(dst, [1, 2, 3, 255, 1, 2, 3, 255, 4, 5, 6, 255, 4, 5, 6, 255]);

        assert!(check_size(7680, 4320).is_ok());
        assert!(check_size(65535, 65535).is_err());

        // Out-of-range regions are ignored rather than panicking.
        scale_region(&src, 2, 1, &mut dst, 4, 1, (0, 0, 5, 1));
        scale_region(&src, 2, 1, &mut dst, 4, 1, (3, 0, 2, 1));
        for (i, s, d) in [(0, 3, 7), (6, 3, 7), (0, 1920, 1), (99, 100, 100)] {
            let (a, b) = span(i, s, d);
            assert!(a < b && b <= s);
        }
    }

    #[test]
    fn letterbox_and_mapping() {
        assert_eq!(dest_rect(800, 600, 1600, 1200), (0, 0, 800, 600));
        assert_eq!(dest_rect(1000, 600, 1600, 1200), (100, 0, 800, 600));
        assert_eq!(dest_rect(800, 800, 1600, 1200), (0, 100, 800, 600));
        assert_eq!(dest_rect(0, 600, 1600, 1200), (0, 0, 0, 0));
        let d = dest_rect(1000, 600, 1600, 1200);
        assert_eq!(to_remote(100, 0, d, 1600, 1200), (0, 0));
        assert_eq!(to_remote(899, 599, d, 1600, 1200), (1598, 1198));
        assert_eq!(to_remote(-50, 9000, d, 1600, 1200), (0, 1199));
        assert_eq!(to_remote(500, 300, (0, 0, 0, 0), 0, 0), (0, 0));
    }

    #[test]
    fn titles_are_sanitised() {
        assert_eq!(title("desk", "desk"), "safe-rdp - desk");
        assert_eq!(title("", "100.64.0.1"), "safe-rdp - 100.64.0.1");
        assert_eq!(title("pc\n\u{1b}[31m", "pc.tail"), "safe-rdp - pc??[31m (pc.tail)");
        assert_eq!(title("a\u{202E}gpj.exe\u{200B}", "t"), "safe-rdp - a?gpj.exe? (t)");
        assert_eq!(title(&"x".repeat(100), "t"), format!("safe-rdp - {} (t)", "x".repeat(64)));
    }

    #[test]
    fn focus_changes_that_move_the_keyboard() {
        const GRAB: u8 = 1;
        const ANCESTOR: u8 = 0;
        const NONLINEAR: u8 = 3;
        // Another window (or the window manager's frame) took the focus, also while we held the
        // keyboard, or the pointer-root focus we had keys through went elsewhere.
        for detail in [ANCESTOR, NONLINEAR, x11::NOTIFY_POINTER] {
            assert!(focus_moved_away(detail, NOTIFY_NORMAL), "{detail}");
            assert!(focus_moved_away(detail, NOTIFY_WHILE_GRABBED), "{detail}");
            // Grabs and ungrabs, ours included, move no focus: letting go on those would only
            // grab again at once.
            assert!(!focus_moved_away(detail, GRAB), "{detail}");
            assert!(!focus_moved_away(detail, x11::NOTIFY_UNGRAB), "{detail}");
        }
        // Focus moving into a child window stays with us.
        assert!(!focus_moved_away(x11::NOTIFY_INFERIOR, NOTIFY_NORMAL));
        // FocusIn: only a focus change gives us the keys, not another client grabbing the
        // keyboard on the root (detail Pointer, to the window under the pointer) or letting go.
        assert!(moves_focus(NOTIFY_NORMAL) && moves_focus(NOTIFY_WHILE_GRABBED));
        assert!(!moves_focus(GRAB) && !moves_focus(x11::NOTIFY_UNGRAB));
        // Under a window manager the focus must move to us, not to the root with the pointer
        // over us (detail Pointer): nothing would tell us once the pointer leaves. Without one
        // keys follow the pointer.
        for mode in [NOTIFY_NORMAL, NOTIFY_WHILE_GRABBED] {
            for has_wm in [false, true] {
                assert!(gains_focus(ANCESTOR, mode, has_wm) && gains_focus(NONLINEAR, mode, has_wm), "{mode} {has_wm}");
            }
            assert!(gains_focus(x11::NOTIFY_POINTER, mode, false), "{mode}");
            assert!(!gains_focus(x11::NOTIFY_POINTER, mode, true), "{mode}");
        }
        for detail in [ANCESTOR, NONLINEAR, x11::NOTIFY_POINTER] {
            for has_wm in [false, true] {
                assert!(!gains_focus(detail, GRAB, has_wm) && !gains_focus(detail, x11::NOTIFY_UNGRAB, has_wm), "{detail} {has_wm}");
            }
        }
    }

    #[test]
    fn focus_changes_that_release_held_keys() {
        const ANCESTOR: u8 = 0;
        const NONLINEAR: u8 = 3;
        for detail in [ANCESTOR, NONLINEAR, x11::NOTIFY_POINTER] {
            // Whenever the focus moves away (the keyboard then goes with it), the pointer-root
            // focus included.
            for mode in [NOTIFY_NORMAL, NOTIFY_WHILE_GRABBED] {
                assert!(keys_released_elsewhere(detail, mode), "{detail} {mode}");
                assert_eq!(keys_released_elsewhere(detail, mode), focus_moved_away(detail, mode));
            }
            // An ungrab, ours included, brings the keys back if anything.
            assert!(!keys_released_elsewhere(detail, x11::NOTIFY_UNGRAB), "{detail}");
        }
        // Another client grabbed the keyboard; with detail Pointer it can be our own grab.
        assert!(keys_released_elsewhere(ANCESTOR, NOTIFY_GRAB) && keys_released_elsewhere(NONLINEAR, NOTIFY_GRAB));
        assert!(!keys_released_elsewhere(x11::NOTIFY_POINTER, NOTIFY_GRAB));
        // Focus moving into a child window stays with us.
        for mode in [NOTIFY_NORMAL, NOTIFY_GRAB, x11::NOTIFY_UNGRAB, NOTIFY_WHILE_GRABBED] {
            assert!(!keys_released_elsewhere(x11::NOTIFY_INFERIOR, mode), "{mode}");
        }
    }

    #[test]
    fn capture_warning_goes_to_those_relying_on_the_default() {
        assert!(capture_warning(false).is_some_and(|w| w.contains("X11") && w.contains("screen capture")));
        assert_eq!(capture_warning(true), None);
    }

    #[test]
    fn sound_problems_never_end_the_session() {
        let wake = Wake::new().unwrap();
        let shared = Shared::new(8, 8, wake.waker().unwrap());
        let mut dec = TileDecoder::new().unwrap();
        let mut sound = Sound::default();
        // Undecodable audio is reported once and skipped; no player is started for it.
        for (seq, codec) in [(1, 99), (2, 99), (3, AUDIO_IMA_ADPCM)] {
            let data: &[u8] = if codec == 99 { &[1, 2, 3, 4] } else { &[0xff; 3] };
            let msg = ServerMsg::Audio { seq, rate: 48000, channels: 2, codec, data };
            assert_eq!(on_server_msg(&shared, &mut dec, msg, None, Some(&mut sound)).unwrap(), None);
        }
        assert!(sound.warned);
        // Audio nobody asked for is ignored.
        let msg = ServerMsg::Audio { seq: 4, rate: 1, channels: 9, codec: 0, data: &[] };
        assert_eq!(on_server_msg(&shared, &mut dec, msg, None, None).unwrap(), None);
    }

    #[test]
    fn size_changes_swap_the_buffer() {
        let wake = Wake::new().unwrap();
        let shared = Shared::new(8, 8, wake.waker().unwrap());
        let mut dec = TileDecoder::new().unwrap();
        let mut tiles = |id: u32, w: usize, h: usize| {
            let msg = codec::pack(id, w, h, &[]).remove(0);
            on_server_msg(&shared, &mut dec, ServerMsg::decode(&msg).unwrap(), None, None)
        };
        shared.ui_fb().resized = false;
        assert_eq!(tiles(1, 8, 8).unwrap(), Some(ClientMsg::Ack(1)));
        assert!(!shared.ui_fb().resized);
        assert_eq!(tiles(2, 16, 4).unwrap(), Some(ClientMsg::Ack(2)));
        let fb = shared.ui_fb();
        assert_eq!((fb.w, fb.h, fb.px.len(), fb.resized), (16, 4, 16 * 4 * 4, true));
        drop(fb);
        assert!(tiles(3, 8193, 8192).is_err());
        assert_eq!(shared.ui_fb().w, 16);
    }

    /// Encodes `frame` the way a host does and feeds it to the viewer's message handler.
    fn deliver(shared: &Shared, codec: &mut (codec::Encoder, TileDecoder), frame: &[u8], w: usize, h: usize, id: u32) {
        let rects = codec.0.encode(frame, w, h);
        let msgs = codec::pack(id, w, h, &rects);
        for (i, m) in msgs.iter().enumerate() {
            let ack = on_server_msg(shared, &mut codec.1, ServerMsg::decode(m).unwrap(), None, None).unwrap();
            assert_eq!(ack, (i + 1 == msgs.len()).then_some(ClientMsg::Ack(id)));
        }
    }

    fn window_pixel(view: &mut View, x: i16, y: i16) -> [u8; 3] {
        let mut px = [0u8; 4];
        view.conn.get_image(view.win, x, y, 1, 1, &mut px).unwrap();
        [px[0], px[1], px[2]]
    }

    /// Shared state whose connection sends into `out`.
    fn linked(out: Arc<OutQueue>) -> Arc<Shared> {
        let wake = Wake::new().unwrap();
        let s = Arc::new(Shared::new(8, 8, wake.waker().unwrap()));
        assert!(s.install(Link { out, stream: None }, 0, 1));
        s
    }

    fn drain_messages(out: &OutQueue) -> Vec<ClientMsg> {
        std::iter::from_fn(|| match out.next(Duration::ZERO) {
            Next::Msg(m) => Some(m),
            _ => None,
        })
        .collect()
    }

    /// Pumps X events until `done` holds (or fails after a few seconds).
    fn pump_until(ui: &mut Ui, mut done: impl FnMut(&mut Ui) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done(ui) {
            assert!(Instant::now() < deadline, "timed out");
            ui.view.conn.read_pending().unwrap();
            ui.pump().unwrap();
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Host capture -> encoder -> decoder -> viewer window, on one display: a gnome-terminal
    /// session on the left is captured and shown 1:1 by a viewer window on the right, which
    /// must then hold exactly the captured pixels. Set SRDP_SCREENSHOT=path to also dump the
    /// whole display as raw BGRA (preceded by width and height as little-endian u32).
    #[test]
    #[ignore = "needs Xvfb, dbus-run-session and gnome-terminal"]
    fn host_to_viewer_pipeline() {
        use crate::platform::linux::capture::Capturer;
        use crate::platform::linux::xvfb::DEFAULT_SESSION;
        let vd = VirtualDisplay::spawn(Some(79), 1600, 600, Some(DEFAULT_SESSION)).unwrap();
        let t = vd.target();
        let st = std::process::Command::new("xsetroot")
            .args(["-solid", "#204060"])
            .env("DISPLAY", vd.display_name())
            .env("XAUTHORITY", vd.xauthority())
            .status()
            .unwrap();
        assert!(st.success());
        let area = Area { left: 0, top: 0, width: 720, height: 480 };
        let mut cap = Capturer::open_on(&t, area).unwrap();
        // Wait until the terminal has drawn something other than the background.
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            cap.next_frame(0).unwrap();
            let busy = cap.pixels().as_chunks::<4>().0.iter().filter(|p| p[..3] != [0x60, 0x40, 0x20]).count();
            if busy > 10_000 {
                break;
            }
            assert!(Instant::now() < deadline, "the session never drew");
            std::thread::sleep(Duration::from_millis(200));
        }
        std::thread::sleep(Duration::from_millis(500)); // let it settle
        cap.next_frame(0).unwrap();

        let (w, h) = (area.width as usize, area.height as usize);
        let wake = Wake::new().unwrap();
        let shared = Arc::new(Shared::new(w, h, wake.waker().unwrap()));
        let view = View::create(Conn::connect(&t).unwrap(), "safe-rdp - pipeline", w, h, false).unwrap();
        let mut ui = Ui::new(view, shared.clone(), false).unwrap();
        let win = ui.view.win;
        ui.view.conn.configure_window(win, x11::CONFIG_X | x11::CONFIG_Y, &[800, 60]).unwrap();
        ui.view.conn.sync().unwrap();
        assert_eq!(ui.view.size, (w, h), "1:1 window expected");

        let mut codec = (codec::Encoder::new().unwrap(), TileDecoder::new().unwrap());
        deliver(&shared, &mut codec, cap.pixels(), w, h, 1);
        pump_until(&mut ui, |ui| ui.view.conn.get_geometry(ui.view.win).is_ok_and(|g| (g.x, g.y) == (800, 60)));
        ui.sync_remote(&shared).unwrap();
        ui.view.conn.sync().unwrap();

        let mut shown = vec![0u8; w * h * 4];
        ui.view.conn.get_image(win, 0, 0, w as u16, h as u16, &mut shown).unwrap();
        let src = cap.pixels();
        let diff = shown.as_chunks::<4>().0.iter().zip(src.as_chunks::<4>().0).filter(|(a, b)| a[..3] != b[..3]).count();
        assert_eq!(diff, 0, "viewer differs from the captured screen in {diff} pixels");

        if let Ok(path) = std::env::var("SRDP_SCREENSHOT") {
            let mut whole = Capturer::open_on(&t, Area { left: 0, top: 0, width: 1600, height: 600 }).unwrap();
            whole.next_frame(0).unwrap();
            let mut out = Vec::new();
            out.extend_from_slice(&1600u32.to_le_bytes());
            out.extend_from_slice(&600u32.to_le_bytes());
            out.extend_from_slice(whole.pixels());
            std::fs::write(path, out).unwrap();
        }
    }

    #[test]
    #[ignore = "needs Xvfb; run on the Linux test host with --ignored"]
    fn renders_frames_and_forwards_input() {
        let vd = VirtualDisplay::spawn(Some(76), 400, 300, None).unwrap();
        let t = vd.target();
        // A 640x480 remote screen: left half red, right half blue, white 2x2 dot at (320, 240).
        let (rw, rh) = (640, 480);
        let mut frame = vec![0u8; rw * rh * 4];
        for (i, px) in frame.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px.copy_from_slice(if i % rw < rw / 2 { &[0, 0, 255, 255] } else { &[255, 0, 0, 255] });
        }

        let wake = Wake::new().unwrap();
        let shared = Arc::new(Shared::new(rw, rh, wake.waker().unwrap()));
        let view = View::create(Conn::connect(&t).unwrap(), "safe-rdp - test", rw, rh, false).unwrap();
        let rx = Arc::new(OutQueue::default());
        assert!(shared.install(Link { out: rx.clone(), stream: None }, 0, 1));
        let mut ui = Ui::new(view, shared.clone(), false).unwrap();
        // 90% of 400x300 keeps the aspect ratio: 360x270, so the image fills the window.
        assert_eq!(ui.view.size, (360, 270));
        ui.view.conn.sync().unwrap();

        let mut codec = (codec::Encoder::new().unwrap(), TileDecoder::new().unwrap());
        deliver(&shared, &mut codec, &frame, rw, rh, 1);
        ui.sync_remote(&shared).unwrap();
        ui.view.conn.sync().unwrap();
        assert_eq!(ui.view.dest, (0, 0, 360, 270));
        assert_eq!(window_pixel(&mut ui.view, 10, 10), [0, 0, 255]);
        assert_eq!(window_pixel(&mut ui.view, 350, 260), [255, 0, 0]);

        // A partial update (green band) is decoded as a dirty region and drawn.
        for y in 100..140 {
            for x in 0..rw {
                frame[(y * rw + x) * 4..(y * rw + x) * 4 + 4].copy_from_slice(&[0, 255, 0, 255]);
            }
        }
        deliver(&shared, &mut codec, &frame, rw, rh, 2);
        let dirty = shared.ui_fb().dirty.unwrap();
        assert!(dirty.y <= 100 && dirty.y + dirty.h >= 140 && dirty.h < rh, "{dirty:?}");
        ui.sync_remote(&shared).unwrap();
        ui.view.conn.sync().unwrap();
        assert_eq!(window_pixel(&mut ui.view, 10, 120 * 270 / 480), [0, 255, 0]);
        assert_eq!(window_pixel(&mut ui.view, 350, 120 * 270 / 480), [0, 255, 0]);
        assert_eq!(window_pixel(&mut ui.view, 10, 10), [0, 0, 255]);

        // Resizing letterboxes: 200x270 shows the image as 200x150 at y=60.
        let mask = x11::CONFIG_WIDTH | x11::CONFIG_HEIGHT;
        ui.view.conn.configure_window(ui.view.win, mask, &[200, 270]).unwrap();
        pump_until(&mut ui, |ui| ui.view.size == (200, 270));
        ui.sync_remote(&shared).unwrap();
        ui.view.conn.sync().unwrap();
        assert_eq!(ui.view.dest, (0, 60, 200, 150));
        assert_eq!(window_pixel(&mut ui.view, 100, 30), [0, 0, 0], "letterbox border");
        assert_eq!(window_pixel(&mut ui.view, 10, 65), [0, 0, 255]);
        assert_eq!(window_pixel(&mut ui.view, 190, 200), [255, 0, 0]);

        // The same through PutImage over the socket.
        ui.view.shm = None;
        ui.view.canvas = None;
        ui.view.conn.clear_area(ui.view.win, 0, 0, 200, 270).unwrap();
        ui.sync_remote(&shared).unwrap();
        ui.view.conn.sync().unwrap();
        assert_eq!(window_pixel(&mut ui.view, 10, 65), [0, 0, 255]);
        assert_eq!(window_pixel(&mut ui.view, 190, 200), [255, 0, 0]);

        // Input: focus the viewer and type / click through XTEST.
        let root_pos = ui.view.conn.get_geometry(ui.view.win).unwrap();
        ui.view.conn.set_input_focus(ui.view.win).unwrap();
        ui.view.conn.sync().unwrap();
        drain_messages(&rx);
        let mut inj = Injector::on(t.clone());
        inj.set_area(Area { left: 0, top: 0, width: 400, height: 300 });
        inj.handle(&ClientMsg::Key { vk: 0x41, scan: 0x1e, flags: 0 });
        inj.handle(&ClientMsg::Key { vk: 0x41, scan: 0x1e, flags: KEY_UP });
        inj.handle(&ClientMsg::Key { vk: 0x2e, scan: 0x53, flags: KEY_EXTENDED });
        inj.handle(&ClientMsg::Key { vk: 0x2e, scan: 0x53, flags: KEY_EXTENDED | KEY_UP });
        // Window (100, 135) is the middle of the image: remote (320, 240).
        inj.handle(&ClientMsg::MouseMove { x: root_pos.x as u16 + 100, y: root_pos.y as u16 + 135 });
        inj.handle(&ClientMsg::MouseButton { button: BTN_LEFT, down: true });
        inj.handle(&ClientMsg::MouseButton { button: BTN_LEFT, down: false });
        inj.handle(&ClientMsg::Wheel { delta: 120, horizontal: false });
        let mut got = Vec::new();
        pump_until(&mut ui, |_| {
            got.extend(drain_messages(&rx));
            got.iter().filter(|m| matches!(m, ClientMsg::Wheel { .. })).count() == 1
        });
        let keys: Vec<_> = got.iter().filter(|m| matches!(m, ClientMsg::Key { .. })).collect();
        assert_eq!(
            keys,
            [
                &ClientMsg::Key { vk: 0x41, scan: 0x1e, flags: 0 },
                &ClientMsg::Key { vk: 0x41, scan: 0x1e, flags: KEY_UP },
                &ClientMsg::Key { vk: 0x2e, scan: 0x53, flags: KEY_EXTENDED },
                &ClientMsg::Key { vk: 0x2e, scan: 0x53, flags: KEY_EXTENDED | KEY_UP },
            ]
        );
        assert!(got.contains(&ClientMsg::MouseMove { x: 320, y: 240 }), "{got:?}");
        assert!(got.contains(&ClientMsg::MouseButton { button: BTN_LEFT, down: true }));
        assert!(got.contains(&ClientMsg::MouseButton { button: BTN_LEFT, down: false }));
        assert!(got.contains(&ClientMsg::Wheel { delta: 120, horizontal: false }));

        // Ctrl+Alt+Enter: full screen (no window manager: the viewer covers the screen itself),
        // and neither Enter press nor release reaches the host.
        drain_messages(&rx);
        let (ctrl, alt, enter) = ((0xa2, 0x1d), (0xa4, 0x38), (0x0d, 0x1c));
        for ((vk, scan), flags) in [(ctrl, 0), (alt, 0), (enter, 0), (enter, KEY_UP), (alt, KEY_UP), (ctrl, KEY_UP)] {
            inj.handle(&ClientMsg::Key { vk, scan, flags });
        }
        pump_until(&mut ui, |ui| ui.view.size == (400, 300));
        assert!(ui.view.fullscreen);
        let got = drain_messages(&rx);
        assert!(!got.iter().any(|m| matches!(m, ClientMsg::Key { scan: 0x1c, .. })), "{got:?}");
        assert_eq!(got.iter().filter(|m| matches!(m, ClientMsg::Key { .. })).count(), 4);

        // WM_DELETE_WINDOW closes the viewer.
        let mut ev = [0u8; 32];
        ev[0] = 33;
        ev[1] = 32;
        ev[4..8].copy_from_slice(&ui.view.win.to_le_bytes());
        ev[8..12].copy_from_slice(&ui.view.atoms.wm_protocols.to_le_bytes());
        ev[12..16].copy_from_slice(&ui.view.atoms.wm_delete.to_le_bytes());
        let win = ui.view.win;
        ui.view.conn.send_event(win, 0, &ev).unwrap();
        pump_until(&mut ui, |ui| ui.closed.is_some());
    }

    /// In full screen the keyboard is grabbed only while the viewer has the focus: once another
    /// local window takes it, typing goes there and nothing reaches the host, and the grab
    /// comes back with the focus.
    #[test]
    #[ignore = "needs Xvfb; run on the Linux test host with --ignored"]
    fn full_screen_lets_the_keyboard_go_with_the_focus() {
        let vd = VirtualDisplay::spawn(Some(83), 400, 300, None).unwrap();
        let t = vd.target();
        let view = View::create(Conn::connect(&t).unwrap(), "safe-rdp - focus", 640, 480, false).unwrap();
        let rx = Arc::new(OutQueue::default());
        let mut ui = Ui::new(view, linked(rx.clone()), false).unwrap();
        // Another local program with a window of its own.
        let mut other = Conn::connect(&t).unwrap();
        let root = other.root();
        let win = other.create_window(root, 0, 0, 50, 50, 1, x11::CW_EVENT_MASK, &[x11::KEY_PRESS_MASK]).unwrap();
        other.map_window(win).unwrap();
        other.sync().unwrap();
        // Nobody else can grab the keyboard while the viewer holds it.
        let viewer_holds_keyboard = |other: &mut Conn| {
            let free = other.grab_keyboard(win).unwrap();
            if free {
                other.ungrab_keyboard().unwrap();
                other.sync().unwrap();
            }
            !free
        };

        ui.view.conn.set_input_focus(ui.view.win).unwrap();
        ui.view.conn.sync().unwrap();
        ui.pump().unwrap();
        assert!(ui.view.focused);
        ui.view.toggle_fullscreen().unwrap();
        pump_until(&mut ui, |ui| ui.view.size == (400, 300) && !ui.view.want_grab);
        assert!(viewer_holds_keyboard(&mut other));

        // The other program takes the focus: the grab goes, and typing reaches it, not the host.
        other.set_input_focus(win).unwrap();
        other.sync().unwrap();
        pump_until(&mut ui, |ui| !ui.view.focused);
        ui.view.conn.sync().unwrap();
        assert!(!viewer_holds_keyboard(&mut other));
        drain_messages(&rx);
        let mut inj = Injector::on(t.clone());
        inj.handle(&ClientMsg::Key { vk: 0x41, scan: 0x1e, flags: 0 });
        inj.handle(&ClientMsg::Key { vk: 0x41, scan: 0x1e, flags: KEY_UP });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !matches!(other.wait_event(Duration::from_millis(100)).unwrap(), Some(Event::Key { press: true, .. })) {
            assert!(Instant::now() < deadline, "the other window got no key");
        }
        std::thread::sleep(Duration::from_millis(200));
        ui.view.conn.read_pending().unwrap();
        ui.pump().unwrap();
        let got = drain_messages(&rx);
        assert!(!got.iter().any(|m| matches!(m, ClientMsg::Key { .. })), "{got:?}");
        // A press still caught before the server let the keyboard go is dropped; its release
        // goes to the other window.
        let key_a = (30 + X_KEYCODE_OFFSET) as u8;
        ui.on_event(Event::Key { press: true, keycode: key_a, time: 0, state: 0 }, None).unwrap();
        assert!(drain_messages(&rx).is_empty());

        // A third program grabs the keyboard on the root and lets go, as a global shortcut does,
        // while the pointer rests over the viewer (which covers the screen). The viewer is told
        // (FocusIn, detail Pointer) but has no focus: it must not take the keyboard, though by
        // the time it looks nobody holds it.
        inj.set_area(Area { left: 0, top: 0, width: 400, height: 300 });
        inj.handle(&ClientMsg::MouseMove { x: 200, y: 150 });
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            // QueryPointer: the top-level window under the pointer.
            let seq = other.send(x11::Req::new(38, 0).u32(root)).unwrap();
            let r = other.reply(seq).unwrap();
            if u32::from_le_bytes(r[12..16].try_into().unwrap()) == ui.view.win {
                break;
            }
            assert!(Instant::now() < deadline, "the pointer is not over the viewer");
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut third = Conn::connect(&t).unwrap();
        assert!(third.grab_keyboard(root).unwrap());
        third.ungrab_keyboard().unwrap();
        third.sync().unwrap();
        ui.view.conn.sync().unwrap();
        let mut seen = Vec::new();
        while let Some(e) = ui.view.conn.poll_event().unwrap() {
            seen.push(e);
        }
        let told = Event::Focus { focus_in: true, detail: x11::NOTIFY_POINTER, mode: NOTIFY_GRAB };
        assert!(seen.contains(&told), "{seen:?}");
        for e in seen {
            ui.on_event(e, None).unwrap();
        }
        assert!(!ui.view.focused);
        // As a later Configure or Map of the window does.
        ui.view.try_grab().unwrap();
        assert!(!viewer_holds_keyboard(&mut other));

        // The focus comes back while the third program holds the keyboard: the grab follows
        // once it lets go.
        assert!(third.grab_keyboard(root).unwrap());
        ui.view.conn.set_input_focus(ui.view.win).unwrap();
        ui.view.conn.sync().unwrap();
        pump_until(&mut ui, |ui| ui.view.focused);
        assert!(ui.view.want_grab, "grabbed while another program held the keyboard");
        third.ungrab_keyboard().unwrap();
        third.sync().unwrap();
        pump_until(&mut ui, |ui| !ui.view.want_grab);
        assert!(viewer_holds_keyboard(&mut other));

        // The press dropped earlier does not hold back the next release of that key.
        drain_messages(&rx);
        inj.handle(&ClientMsg::Key { vk: 0x41, scan: 0x1e, flags: 0 });
        inj.handle(&ClientMsg::Key { vk: 0x41, scan: 0x1e, flags: KEY_UP });
        let mut keys = Vec::new();
        pump_until(&mut ui, |_| {
            keys.extend(drain_messages(&rx).into_iter().filter(|m| matches!(m, ClientMsg::Key { .. })));
            keys.len() >= 2
        });
        assert_eq!(keys, [ClientMsg::Key { vk: 0x41, scan: 0x1e, flags: 0 }, ClientMsg::Key { vk: 0x41, scan: 0x1e, flags: KEY_UP }]);
    }

    /// Without a window manager keys follow the pointer (pointer-root focus). When another
    /// program takes the focus from there, the full-screen viewer lets the keyboard go and the
    /// host lets go of the keys it holds.
    #[test]
    #[ignore = "needs Xvfb; run on the Linux test host with --ignored"]
    fn full_screen_lets_go_of_the_pointer_root_focus() {
        let vd = VirtualDisplay::spawn(Some(91), 400, 300, None).unwrap();
        let t = vd.target();
        let view = View::create(Conn::connect(&t).unwrap(), "safe-rdp - pointer root", 640, 480, false).unwrap();
        let rx = Arc::new(OutQueue::default());
        let mut ui = Ui::new(view, linked(rx.clone()), false).unwrap();
        let mut other = Conn::connect(&t).unwrap();
        let root = other.root();
        let win = other.create_window(root, 0, 0, 50, 50, 1, x11::CW_EVENT_MASK, &[x11::KEY_PRESS_MASK]).unwrap();
        other.map_window(win).unwrap();
        other.sync().unwrap();
        assert!(ui.view.focused, "no window manager: keys follow the pointer");
        ui.view.toggle_fullscreen().unwrap();
        pump_until(&mut ui, |ui| ui.view.size == (400, 300) && !ui.view.want_grab);

        // Ctrl held down over the viewer reaches the host. Our own grab (FocusOut, detail
        // Pointer) released nothing.
        let mut inj = Injector::on(t.clone());
        inj.set_area(Area { left: 0, top: 0, width: 400, height: 300 });
        inj.handle(&ClientMsg::MouseMove { x: 200, y: 150 });
        inj.handle(&ClientMsg::Key { vk: 0xa2, scan: 0x1d, flags: 0 });
        let mut got = Vec::new();
        pump_until(&mut ui, |_| {
            got.extend(drain_messages(&rx));
            got.iter().any(|m| matches!(m, ClientMsg::Key { .. }))
        });
        assert!(!got.contains(&ClientMsg::ReleaseAll), "{got:?}");
        assert!(ui.mods.contains(&KEY_LEFTCTRL));

        // Another program takes the focus: the grab goes, and so does the key on the host.
        other.set_input_focus(win).unwrap();
        other.sync().unwrap();
        pump_until(&mut ui, |ui| !ui.view.focused);
        ui.view.conn.sync().unwrap();
        let got = drain_messages(&rx);
        assert!(got.contains(&ClientMsg::ReleaseAll), "{got:?}");
        assert!(ui.mods.is_empty());
        let free = other.grab_keyboard(win).unwrap();
        assert!(free, "the viewer kept the keyboard");
        other.ungrab_keyboard().unwrap();
        inj.handle(&ClientMsg::Key { vk: 0xa2, scan: 0x1d, flags: KEY_UP });
    }

    /// Waits until the pointer is over `win`, a top-level window.
    fn wait_pointer_over(conn: &mut Conn, win: u32) {
        let root = conn.root();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            // QueryPointer: the top-level window under the pointer.
            let seq = conn.send(x11::Req::new(38, 0).u32(root)).unwrap();
            let r = conn.reply(seq).unwrap();
            if u32::from_le_bytes(r[12..16].try_into().unwrap()) == win {
                return;
            }
            assert!(Instant::now() < deadline, "the pointer is not over window {win:#x}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Under a window manager that focuses the root when nothing else is left to focus, the
    /// full-screen viewer under the pointer is told (FocusIn, detail Pointer) but nothing when
    /// the pointer leaves: it must not take the keyboard for that, or what is typed into the
    /// window focused next would reach the host. The test plays the window manager.
    #[test]
    #[ignore = "needs Xvfb; run on the Linux test host with --ignored"]
    fn full_screen_ignores_pointer_focus_under_a_window_manager() {
        let vd = VirtualDisplay::spawn(Some(93), 400, 300, None).unwrap();
        let t = vd.target();
        // Announced the EWMH way, so the viewer knows there is a window manager.
        let mut wm = Conn::connect(&t).unwrap();
        let root = wm.root();
        let check = wm.create_window(root, 0, 0, 1, 1, 1, 0, &[]).unwrap();
        let supporting = wm.atom("_NET_SUPPORTING_WM_CHECK").unwrap();
        for w in [root, check] {
            wm.change_property(w, supporting, x11::ATOM_WINDOW, 32, &check.to_le_bytes()).unwrap();
        }
        wm.sync().unwrap();
        let view = View::create(Conn::connect(&t).unwrap(), "safe-rdp - pointer focus", 640, 480, true).unwrap();
        assert!(view.has_wm && view.fullscreen && !view.focused);
        let rx = Arc::new(OutQueue::default());
        let mut ui = Ui::new(view, linked(rx.clone()), false).unwrap();
        ui.view.conn.sync().unwrap();
        let viewer = ui.view.win;
        // Another local program (a terminal, a password prompt) with a window of its own.
        let mut other = Conn::connect(&t).unwrap();
        let win = other.create_window(root, 0, 0, 50, 50, 1, x11::CW_EVENT_MASK, &[x11::KEY_PRESS_MASK]).unwrap();
        other.map_window(win).unwrap();
        other.sync().unwrap();
        let viewer_holds_keyboard = |other: &mut Conn| {
            let free = other.grab_keyboard(win).unwrap();
            if free {
                other.ungrab_keyboard().unwrap();
                other.sync().unwrap();
            }
            !free
        };

        // The window manager shows the viewer full screen on top and focuses it: it takes the
        // keyboard.
        let mask = x11::CONFIG_X | x11::CONFIG_Y | x11::CONFIG_WIDTH | x11::CONFIG_HEIGHT | x11::CONFIG_STACK_MODE;
        wm.configure_window(viewer, mask, &[0, 0, 400, 300, 0]).unwrap();
        wm.set_input_focus(viewer).unwrap();
        wm.sync().unwrap();
        pump_until(&mut ui, |ui| ui.view.size == (400, 300) && ui.view.focused && !ui.view.want_grab);
        assert!(viewer_holds_keyboard(&mut other));

        // A dialog takes the focus: the viewer lets the keyboard go.
        other.set_input_focus(win).unwrap();
        other.sync().unwrap();
        pump_until(&mut ui, |ui| !ui.view.focused);
        ui.view.conn.sync().unwrap();
        assert!(!viewer_holds_keyboard(&mut other));

        // The dialog is answered while the pointer rests over the viewer, and the window manager,
        // with nothing else to focus, focuses the root: keys now follow the pointer.
        let mut inj = Injector::on(t.clone());
        inj.set_area(Area { left: 0, top: 0, width: 400, height: 300 });
        inj.handle(&ClientMsg::MouseMove { x: 200, y: 150 });
        wait_pointer_over(&mut other, viewer);
        wm.set_input_focus(root).unwrap();
        wm.sync().unwrap();
        ui.view.conn.sync().unwrap();
        let mut seen = Vec::new();
        while let Some(e) = ui.view.conn.poll_event().unwrap() {
            seen.push(e);
        }
        let told = Event::Focus { focus_in: true, detail: x11::NOTIFY_POINTER, mode: NOTIFY_NORMAL };
        assert!(seen.contains(&told), "{seen:?}");
        for e in seen {
            ui.on_event(e, None).unwrap();
        }
        assert!(!ui.view.focused);
        assert!(!viewer_holds_keyboard(&mut other));

        // The pointer moves on to the other program's window (on another monitor, say), which
        // is then focused. The viewer is told nothing, and holds no keyboard: typing goes to
        // that window, and nothing reaches the host.
        wm.configure_window(win, x11::CONFIG_STACK_MODE, &[0]).unwrap();
        wm.sync().unwrap();
        inj.handle(&ClientMsg::MouseMove { x: 25, y: 25 });
        wait_pointer_over(&mut other, win);
        other.set_input_focus(win).unwrap();
        other.sync().unwrap();
        ui.view.conn.sync().unwrap();
        ui.pump().unwrap();
        assert!(!ui.view.focused);
        assert!(!viewer_holds_keyboard(&mut other));
        drain_messages(&rx);
        inj.handle(&ClientMsg::Key { vk: 0x41, scan: 0x1e, flags: 0 });
        inj.handle(&ClientMsg::Key { vk: 0x41, scan: 0x1e, flags: KEY_UP });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !matches!(other.wait_event(Duration::from_millis(100)).unwrap(), Some(Event::Key { press: true, .. })) {
            assert!(Instant::now() < deadline, "the other window got no key");
        }
        std::thread::sleep(Duration::from_millis(200));
        ui.view.conn.read_pending().unwrap();
        ui.pump().unwrap();
        let got = drain_messages(&rx);
        assert!(!got.iter().any(|m| matches!(m, ClientMsg::Key { .. })), "{got:?}");

        // Focused by the window manager again, the viewer takes the keyboard back.
        wm.set_input_focus(viewer).unwrap();
        wm.sync().unwrap();
        pump_until(&mut ui, |ui| ui.view.focused && !ui.view.want_grab);
        assert!(viewer_holds_keyboard(&mut other));
    }

    /// A window manager counts only while its check window is there and names itself: one that
    /// crashed leaves the root's property behind, and the viewer must then go full screen (and
    /// take the keys) by itself.
    #[test]
    #[ignore = "needs Xvfb; run on the Linux test host with --ignored"]
    fn a_window_manager_that_is_gone_does_not_count() {
        let vd = VirtualDisplay::spawn(Some(96), 400, 300, None).unwrap();
        let t = vd.target();
        let mut wm = Conn::connect(&t).unwrap();
        let root = wm.root();
        let supporting = wm.atom("_NET_SUPPORTING_WM_CHECK").unwrap();
        let check = wm.create_window(root, 0, 0, 1, 1, 1, 0, &[]).unwrap();
        wm.change_property(root, supporting, x11::ATOM_WINDOW, 32, &check.to_le_bytes()).unwrap();
        wm.sync().unwrap();
        let mut c = Conn::connect(&t).unwrap();
        assert!(!wm_running(&mut c).unwrap(), "the check window does not name itself");
        wm.change_property(check, supporting, x11::ATOM_WINDOW, 32, &check.to_le_bytes()).unwrap();
        wm.sync().unwrap();
        assert!(wm_running(&mut c).unwrap());
        drop(wm);
        let deadline = Instant::now() + Duration::from_secs(5);
        while wm_running(&mut c).unwrap() {
            assert!(Instant::now() < deadline, "the check window outlived its client");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(c.get_property(root, supporting, x11::ATOM_WINDOW, 4, false).unwrap().value, check.to_le_bytes());
        let view = View::create(c, "safe-rdp - no wm", 640, 480, true).unwrap();
        assert!(!view.has_wm && view.fullscreen && view.focused);
    }

    /// Keys typed into the viewer: in a window Super and what is typed with it stay local; the
    /// auto-repeats of a hotkey's Enter go nowhere, also once Ctrl and Alt are up, and do not
    /// toggle full screen again.
    #[test]
    #[ignore = "needs Xvfb; run on the Linux test host with --ignored"]
    fn super_in_a_window_and_hotkey_repeats_stay_local() {
        let vd = VirtualDisplay::spawn(Some(97), 400, 300, None).unwrap();
        let view = View::create(Conn::connect(&vd.target()).unwrap(), "safe-rdp - keys", 640, 480, false).unwrap();
        let rx = Arc::new(OutQueue::default());
        let mut ui = Ui::new(view, linked(rx.clone()), false).unwrap();
        let key = |evdev: u16| (evdev + X_KEYCODE_OFFSET) as u8;
        let (ctrl, alt, enter, e, a) = (key(KEY_LEFTCTRL), key(KEY_LEFTALT), key(KEY_ENTER), key(18), key(30));
        let type_keys = |ui: &mut Ui, keys: &[(bool, u8)]| {
            for &(press, k) in keys {
                ui.on_key(press, k).unwrap();
            }
            drain_messages(&rx)
                .into_iter()
                .filter_map(|m| match m {
                    ClientMsg::Key { vk, flags, .. } => Some((flags & KEY_UP == 0, vk)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };

        // Super+E (and its repeats) stays local in a window; A after it goes to the host.
        let win = key(KEY_LEFTMETA);
        let sent = type_keys(&mut ui, &[(true, win), (true, win), (true, e), (true, e), (false, e), (false, win), (true, a), (false, a)]);
        assert_eq!(sent, [(true, 0x41), (false, 0x41)]);

        // A held on the host before Super or Ctrl+Alt: its repeats and release still go there.
        let sent = type_keys(&mut ui, &[(true, a), (true, win), (true, a), (false, a), (false, win)]);
        assert_eq!(sent, [(true, 0x41), (true, 0x41), (false, 0x41)]);
        let sent = type_keys(&mut ui, &[(true, enter), (true, ctrl), (true, alt), (true, enter), (false, enter), (false, alt), (false, ctrl)]);
        assert_eq!(sent, [(true, 0x0d), (true, 0xa2), (true, 0xa4), (true, 0x0d), (false, 0x0d), (false, 0xa4), (false, 0xa2)]);
        assert!(!ui.view.fullscreen, "a repeat of Enter is no hotkey");

        // Ctrl+Alt+Enter held, Ctrl and Alt let go first: the repeats of Enter go nowhere, and
        // full screen is toggled once.
        let sent = type_keys(&mut ui, &[(true, ctrl), (true, alt), (true, enter), (true, enter), (false, ctrl), (false, alt)]);
        assert_eq!(sent, [(true, 0xa2), (true, 0xa4), (false, 0xa2), (false, 0xa4)]);
        assert!(ui.view.fullscreen);
        let sent = type_keys(&mut ui, &[(true, enter), (true, enter), (false, enter), (true, enter), (false, enter)]);
        assert_eq!(sent, [(true, 0x0d), (false, 0x0d)], "Enter is a key again once let go");

        // In full screen Super goes to the host.
        let sent = type_keys(&mut ui, &[(true, win), (true, e), (false, e), (false, win)]);
        assert_eq!(sent, [(true, 0x5b), (true, 0x45), (false, 0x45), (false, 0x5b)]);
    }
}
