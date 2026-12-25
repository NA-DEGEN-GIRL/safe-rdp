//! One viewer session: connecting (and reconnecting), the host's messages, the input the user
//! makes, and what the Java side is told (`Event`s, which its event thread takes with `next_event`).
//!
//! Threads: the control thread connects and then reads the host's messages (decoding into the
//! framebuffer, as the Linux viewer's network thread does); a writer thread per connection sends
//! the `OutQueue`; the render thread draws (render.rs); an upload thread sends the files Java
//! hands over. Input comes from Java's UI thread.
//!
//! Files from the host are taken only when asked for (`CMD_PULL`, `viewer::Pull`) and saved,
//! checked, in the app's own folder (`files::Incoming`); Java then moves each one to Downloads.

use crate::audio::AudioReceiver;
use crate::channel::{self, Psk};
use crate::codec;
use crate::files;
use crate::flow::Backlog;
use crate::keymap;
use crate::log;
use crate::proto::*;
use crate::render::{Pointer, Renderer, Screen};
use crate::touch::{Action, FOLLOW_MARGIN_DP, Mode, Touch};
use crate::util::{Error, Result, native_lines};
use crate::view::View;
use crate::viewer::{self, Arrived, Connection, EndKind, Next, OutQueue, Pull, Pulse, RateMeter, TileDecoder, ViewerOptions};
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::net::{Shutdown, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Largest remote screen this viewer takes as it is (two 4K screens' worth); a larger one is
/// asked to scale itself down. Phones have the memory for a few copies of that, not of 64 Mpx.
const MAX_PIXELS: usize = 2 * 3840 * 2160;

/// Session states, as `Event::Status` reports them.
pub const CONNECTING: u8 = 0;
pub const CONNECTED: u8 = 1;
pub const RECONNECTING: u8 = 2;
pub const ENDED: u8 = 3;
/// No connection, and nothing kept of the remote screen, until `CMD_RETRY`: the user is not
/// looking (`CMD_LOCK`), or the key cannot be used again without them.
pub const LOCKED: u8 = 4;

/// Commands (`Session::command`).
pub const CMD_SAS: i32 = 1;
pub const CMD_REFRESH: i32 = 2;
pub const CMD_RELEASE_ALL: i32 = 3;
pub const CMD_PAUSE: i32 = 4;
pub const CMD_RESUME: i32 = 5;
pub const CMD_RESET_VIEW: i32 = 6;
pub const CMD_TRACKPAD: i32 = 7;
pub const CMD_DIRECT: i32 = 8;
/// Asks for the files copied on the host.
pub const CMD_PULL: i32 = 9;
/// Closes the connection and wipes what it showed; the session waits for `CMD_RETRY`.
pub const CMD_LOCK: i32 = 10;
/// Connects again at once: after a lock, in place of the wait for the next try, or in place of
/// a connection that has gone quiet. One that answers stays.
pub const CMD_RETRY: i32 = 11;

/// `Event::FileDone` kinds.
pub const FILE_SENT: u8 = 0;
pub const FILE_RECEIVED: u8 = 1;
/// The host sent files after the request had run out (once per request).
pub const FILE_TOO_LATE: u8 = 2;

/// What the app says in the user's language in place of `text`, why a connection failed or ended
/// or a notice of the host: a number of `SessionActivity.KNOWN`; 0: `text` is all there is.
fn known(text: &str) -> u8 {
    use viewer::Failure;
    match text.strip_prefix(viewer::REFUSED).unwrap_or(text) {
        TAKEN_OVER | IN_USE => return 1,
        NO_COPIED_FILES => return 3,
        ALREADY_SENDING => return 4,
        MONITOR_GONE => return 5,
        OTHER_MONITOR => return 6,
        _ => {}
    }
    match viewer::failure(text) {
        Failure::Other => 0,
        Failure::NoAnswer => 7,
        Failure::NotSharing => 8,
        Failure::NotFound => 9,
        Failure::WrongKey => 10,
        Failure::Version => 11,
        Failure::NotSafeRdp => 12,
        Failure::TurnedAway => 13,
        Failure::NoScreen => 14,
    }
}
/// That the host closed the connection again, right after it was made again by itself.
const CLOSED_AGAIN: u8 = 2;
/// Why a file did not arrive (number 15 of `SessionActivity.KNOWN`).
const LOST: &str = "the connection was lost";

/// Files from the host received at once at most.
const MAX_DOWNLOADS: usize = 8;

/// What Java is told, encoded as `[kind, fields...]` (little-endian) for `Native.nextEvent`.
pub enum Event {
    /// `CONNECTED` once there is a picture; `Hello` comes before it, with the connection.
    Status(u8, String),
    /// The session is over: why, as `known` and as it is (empty: at the user's request).
    Ended(u8, String),
    Hello { flags: u32, width: u16, height: u16, monitor: u8, monitors: u8, name: String },
    Cursor(Cursor),
    Clipboard(String),
    /// Something the host says, as `known` and as it is.
    Notice(u8, String),
    State(u8, u32),
    Stats(String),
    Haptic,
    /// A file going up or coming down: bytes done of `total`. No name: none is under way.
    Transfer { up: bool, done: u64, total: u64, name: String },
    /// A file sent (the host's answer) or received (`detail`: where it was saved), or not
    /// (why: `LOST` in the user's language).
    FileDone { kind: u8, ok: bool, name: String, detail: String },
    /// Seconds the host has given no answer (0: it answers again).
    Quiet(u32),
    /// The host cannot show its screen (`SCREEN_BLOCKED`), until there is a picture again.
    Blocked(bool),
}

impl Event {
    pub fn encode(&self) -> Vec<u8> {
        let mut b = Vec::new();
        match self {
            Event::Status(s, text) => {
                b.extend([1, *s]);
                b.extend(text.as_bytes());
            }
            Event::Ended(known, text) => {
                b.extend([1, ENDED, *known]);
                b.extend(text.as_bytes());
            }
            Event::Hello { flags, width, height, monitor, monitors, name } => {
                b.push(2);
                b.extend(flags.to_le_bytes());
                b.extend(width.to_le_bytes());
                b.extend(height.to_le_bytes());
                b.extend([*monitor, *monitors]);
                b.extend(name.as_bytes());
            }
            Event::Cursor(c) => b.extend([3, *c as u8]),
            Event::Clipboard(t) => {
                b.push(4);
                b.extend(t.as_bytes());
            }
            Event::Notice(known, t) => {
                b.extend([5, *known]);
                b.extend(t.as_bytes());
            }
            Event::State(k, v) => {
                b.extend([6, *k]);
                b.extend(v.to_le_bytes());
            }
            Event::Stats(t) => {
                b.push(7);
                b.extend(t.as_bytes());
            }
            Event::Haptic => b.push(8),
            Event::Transfer { up, done, total, name } => {
                b.extend([9, *up as u8]);
                b.extend(done.to_le_bytes());
                b.extend(total.to_le_bytes());
                b.extend(name.as_bytes());
            }
            Event::FileDone { kind, ok, name, detail } => {
                b.extend([10, *kind, *ok as u8]);
                b.extend((name.len() as u16).to_le_bytes());
                b.extend(name.as_bytes());
                b.push(if detail == LOST { 15 } else { 0 });
                b.extend(detail.as_bytes());
            }
            Event::Quiet(secs) => {
                b.push(11);
                b.extend(secs.to_le_bytes());
            }
            Event::Blocked(on) => b.extend([12, *on as u8]),
        }
        b
    }
}

/// Files Java handed over to be sent, one after another.
#[derive(Default)]
struct Uploads {
    queue: VecDeque<(File, String)>,
    running: bool,
    next_id: u32,
    /// Sent files waiting for the host's `FileResult`.
    sent: HashMap<u32, String>,
}

/// The pre-shared key, however it is held.
pub type Key = Box<dyn Psk + Send + Sync>;

/// Events that may wait in the queue at most: Java takes them as they come, so this many only
/// pile up if the host floods (the kinds it can repeat are merged first, `emit`).
const MAX_EVENTS: usize = 256;

struct Input {
    touch: Touch,
    /// Mouse buttons held (Android's MotionEvent button bits).
    buttons: i32,
    /// Wheel movement from a mouse or touchpad not sent yet (fractions of a unit).
    wheel: (f32, f32),
}

impl Input {
    /// Forgets held buttons, half-made gestures and partial wheel steps (what the host was told
    /// is released separately, by `ClientMsg::ReleaseAll` or a new connection).
    fn reset(&mut self) {
        self.touch.cancel();
        self.buttons = 0;
        self.wheel = (0.0, 0.0);
    }

    /// The remote screen measures `w` by `h` now: the pointer keeps its place on it (the middle,
    /// to begin with).
    fn remote_size(&mut self, view: &mut View, w: f32, h: f32) {
        let (px, py) = self.touch.pointer();
        let at = if (px, py) == (0.0, 0.0) { (0.5, 0.5) } else { (px / view.rw, py / view.rh) };
        view.set_remote(w, h);
        self.touch.set_pointer(view, at.0 * w, at.1 * h);
    }
}

/// How a connection's reading ended: a link problem is classified as the desktop viewers do; a
/// message that cannot be decoded is the host's fault, and reconnecting would not help.
type ReadEnd = (EndKind, Error);

fn fatal(e: Error) -> ReadEnd {
    (EndKind::Fatal, e)
}

pub struct Session {
    target: String,
    key: Key,
    opts: Mutex<ViewerOptions>,
    /// View only by the user's choice; `is_view_only` adds the host's.
    view_only: bool,
    /// The app is back at a session it had before Android ended its process.
    returning: bool,
    pub screen: Arc<Screen>,
    pub renderer: Arc<Renderer>,
    out: Mutex<Option<Arc<OutQueue>>>,
    stream: Mutex<Option<TcpStream>>,
    // Lock order: `input`, then `screen.view`, then `screen.pointer`.
    input: Mutex<Input>,
    events: Mutex<VecDeque<Event>>,
    events_cv: Condvar,
    /// Set once by `close`; the control thread waits on `events_cv` between reconnect attempts.
    stopped: AtomicBool,
    ended: AtomicBool,
    /// No connection until `CMD_RETRY` (`LOCKED`).
    locked: AtomicBool,
    /// `CMD_RETRY` came: the next attempt is due.
    retry: AtomicBool,
    /// The host gives no answer (`Event::Quiet`).
    quiet: AtomicBool,
    /// The host's capability flags of the current connection.
    flags: AtomicU32,
    /// Off the screen: frames are not acknowledged (so the host stops sending them), sound is not
    /// played and the host's clipboard text waits in `held_clipboard`.
    paused: AtomicBool,
    /// The newest frame not acknowledged while paused (`u64::MAX`: none).
    unacked: AtomicU64,
    held_clipboard: Mutex<Option<String>>,
    /// The host's latest notice, and when it came.
    last_notice: Mutex<Option<(Instant, String)>>,
    /// Where files from the host are received (None: not at all).
    incoming: Option<PathBuf>,
    started: Instant,
    pull: Mutex<Pull>,
    uploads: Mutex<Uploads>,
}

impl Session {
    pub fn start(
        target: String,
        key: Key,
        opts: ViewerOptions,
        mode: Mode,
        density: f32,
        incoming: Option<PathBuf>,
        returning: bool,
    ) -> Result<Arc<Session>> {
        let density = if density.is_finite() { density.clamp(0.5, 8.0) } else { 1.0 };
        let screen = Arc::new(Screen::new(density));
        let renderer = Renderer::new();
        renderer.start(screen.clone())?;
        let s = Arc::new(Session {
            target,
            key,
            view_only: opts.view_only,
            returning,
            opts: Mutex::new(opts),
            screen,
            renderer,
            out: Mutex::new(None),
            stream: Mutex::new(None),
            input: Mutex::new(Input { touch: Touch::new(mode, density), buttons: 0, wheel: (0.0, 0.0) }),
            events: Mutex::new(VecDeque::new()),
            events_cv: Condvar::new(),
            stopped: AtomicBool::new(false),
            ended: AtomicBool::new(false),
            locked: AtomicBool::new(false),
            retry: AtomicBool::new(false),
            quiet: AtomicBool::new(false),
            flags: AtomicU32::new(0),
            paused: AtomicBool::new(false),
            unacked: AtomicU64::new(u64::MAX),
            held_clipboard: Mutex::new(None),
            last_notice: Mutex::new(None),
            incoming,
            started: Instant::now(),
            pull: Mutex::new(Pull::default()),
            uploads: Mutex::new(Uploads::default()),
        });
        let me = s.clone();
        let spawned = std::thread::Builder::new().name("session".into()).spawn(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| me.control()));
            if r.is_err() {
                me.end(0, "the viewer failed while handling the host's data (out of memory?)".into());
            }
            // A tiles message decoding when the session was closed may have drawn after the
            // first wipe.
            me.screen.wipe();
        });
        if let Err(e) = spawned {
            s.renderer.stop();
            return Err(e.into());
        }
        Ok(s)
    }

    /// View only, by the user's choice or the host's (`F_VIEW_ONLY`).
    fn is_view_only(&self) -> bool {
        self.view_only || self.flags.load(Ordering::SeqCst) & F_VIEW_ONLY != 0
    }

    /// Files both ways: not in a view-only session, which changes nothing on the host.
    fn files_allowed(&self) -> bool {
        self.flags.load(Ordering::SeqCst) & F_FILES != 0 && !self.is_view_only()
    }

    /// Session time for `Pull`.
    fn ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// Queues an event for Java. Of the kinds a host can send over and over only the newest
    /// waits, so a flood neither grows the queue nor stacks dialogs.
    fn emit(&self, e: Event) {
        let mut q = lock(&self.events);
        // After the end nothing more: the end is the last event Java sees.
        if self.ended.load(Ordering::SeqCst) {
            return;
        }
        let same = |old: &Event| match (old, &e) {
            (Event::Clipboard(_), Event::Clipboard(_))
            | (Event::Notice(..), Event::Notice(..))
            | (Event::Cursor(_), Event::Cursor(_))
            | (Event::Stats(_), Event::Stats(_))
            | (Event::Quiet(_), Event::Quiet(_))
            | (Event::Blocked(_), Event::Blocked(_))
            | (Event::Haptic, Event::Haptic) => true,
            (Event::State(a, _), Event::State(b, _)) => a == b,
            (Event::Transfer { up: a, .. }, Event::Transfer { up: b, .. }) => a == b,
            _ => false,
        };
        if let Some(i) = q.iter().position(same) {
            q[i] = e;
        } else if q.len() < MAX_EVENTS || matches!(e, Event::Status(..) | Event::Hello { .. } | Event::FileDone { .. }) {
            // A file's end is never dropped: Java moves the file to Downloads on it. They come no
            // faster than the user's own uploads and pulls (`Pull` caps one at `PULL_MAX_FILES`).
            q.push_back(e);
        }
        drop(q);
        self.events_cv.notify_all();
    }

    /// The next event for Java, waiting for one; `None` once the session ended and all were taken.
    pub fn next_event(&self) -> Option<Event> {
        let mut q = lock(&self.events);
        loop {
            if let Some(e) = q.pop_front() {
                return Some(e);
            }
            if self.ended.load(Ordering::SeqCst) {
                return None;
            }
            q = self.events_cv.wait(q).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// The session is over (with `reason`, and what the app says of it: `known`); everything it
    /// showed is wiped.
    fn end(&self, known: u8, reason: String) {
        {
            // Under the queue's lock: `next_event` sees the end only with its event queued.
            let mut q = lock(&self.events);
            if self.ended.load(Ordering::SeqCst) {
                return;
            }
            q.push_back(Event::Ended(known, reason.clone()));
            self.ended.store(true, Ordering::SeqCst);
        }
        self.events_cv.notify_all();
        if !reason.is_empty() {
            log!("session ended: {reason}");
        }
        self.renderer.stop();
        self.screen.wipe();
        lock(&self.held_clipboard).take();
    }

    /// Ends the session at the user's request (again: nothing more happens).
    pub fn close(&self) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        self.disconnect();
        self.wake();
        self.end(0, String::new());
    }

    /// Closes the connection, if there is one, once what is held down was let go.
    fn disconnect(&self) {
        if let Some(out) = lock(&self.out).as_ref()
            && !self.is_view_only()
            && out.send(ClientMsg::ReleaseAll)
        {
            // Let the release go out before the socket closes; the writer is quick.
            std::thread::sleep(Duration::from_millis(30));
        }
        if let Some(s) = lock(&self.stream).take() {
            let _ = s.shutdown(Shutdown::Both);
        }
        if let Some(out) = lock(&self.out).as_ref() {
            out.close();
        }
    }

    /// Nothing of the remote screen, nor of what the host copied, stays on the phone.
    fn blank(&self) {
        self.screen.wipe();
        lock(&self.held_clipboard).take();
        self.renderer.redraw();
    }

    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    fn locked(&self) -> bool {
        self.locked.load(Ordering::SeqCst)
    }

    /// Has `wait` look again at what was changed for it.
    fn wake(&self) {
        // Under the lock it looks under: a change made between its look and its wait is not missed.
        drop(lock(&self.events));
        self.events_cv.notify_all();
    }

    /// Waits until the next attempt to connect is due: `d` from now, or at once with `CMD_RETRY`,
    /// which alone ends the wait of a locked session. False if the session was closed.
    fn wait(&self, d: Duration) -> bool {
        let until = Instant::now() + d;
        let mut told = false;
        let mut q = lock(&self.events);
        loop {
            let now = Instant::now();
            if self.stopped() {
                return false;
            } else if self.retry.load(Ordering::SeqCst) {
                return true;
            } else if self.locked() && !told {
                told = true;
                drop(q);
                // Also after `CMD_LOCK` did it: a message being decoded then may have drawn since.
                self.blank();
                self.emit(Event::Status(LOCKED, String::new()));
                q = lock(&self.events);
            } else if self.locked() {
                q = self.events_cv.wait(q).unwrap_or_else(PoisonError::into_inner);
            } else if now >= until {
                return true;
            } else {
                q = self.events_cv.wait_timeout(q, until - now).unwrap_or_else(PoisonError::into_inner).0;
            }
        }
    }

    fn send(&self, m: ClientMsg) {
        if let Some(out) = lock(&self.out).as_ref() {
            out.send(m);
        }
    }

    fn connect(&self, reconnect: bool, instance_in_hello: bool) -> Result<Connection> {
        let opts = {
            let mut o = lock(&self.opts);
            o.reconnect = reconnect;
            o.instance_in_hello = instance_in_hello;
            ViewerOptions { ..*o }
        };
        viewer::connect(&self.target, &opts, &*self.key)
    }

    /// Connects, then runs connections and reconnects until the session ends.
    fn control(&self) {
        self.emit(Event::Status(CONNECTING, self.target.clone()));
        // The app coming back to a session by itself does not take the host from another viewer,
        // and may find the phone's network not up yet: as after a lost connection.
        self.retry.store(self.returning, Ordering::SeqCst);
        let first = if self.returning { self.reconnect(false) } else { self.connect(false, false) };
        let mut conn = match first {
            Err(_) if self.locked() => self.reconnect(false),
            r => r,
        };
        let mut reconnected = false;
        loop {
            let c = match conn {
                Ok(c) => c,
                Err(e) => return self.end(known(&e.to_string()), e.to_string()),
            };
            let announced = c.flags & F_INSTANCE != 0;
            let started = Instant::now();
            let (kind, reason) = self.run(c);
            if self.stopped() {
                return self.end(0, String::new());
            }
            // Closed by `CMD_LOCK` (whether or not `CMD_RETRY` followed already), it is not over.
            if !self.locked() {
                let notice = lock(&self.last_notice).take().map(|(t, text)| (t.elapsed(), text));
                let since_notice = notice.as_ref().map(|n| n.0);
                if !self.retry.load(Ordering::SeqCst) && !viewer::should_reconnect(kind, started.elapsed(), reconnected, since_notice) {
                    // The host's last words say more than that it closed the connection.
                    return match notice.filter(|n| n.0 < viewer::NOTICE_GRACE) {
                        Some((_, said)) => self.end(known(&said), said),
                        None if reason == channel::CLOSED => self.end(CLOSED_AGAIN, reason),
                        None => self.end(known(&reason), reason),
                    };
                }
                log!("connection lost: {reason}");
                self.emit(Event::Status(RECONNECTING, reason));
            }
            conn = self.reconnect(announced);
            reconnected = true;
        }
    }

    /// Connects again, for `RECONNECT_FOR` at most (counted anew from each `CMD_RETRY`). A key
    /// that has become unusable meanwhile locks the session, for the user to unlock both. The
    /// error is empty if the session was closed.
    fn reconnect(&self, announced: bool) -> Result<Connection> {
        let (mut since, mut attempt) = (Instant::now(), 0);
        let (mut unanswered, mut unlocked) = (false, false);
        loop {
            if !self.wait(viewer::reconnect_delay(attempt)) {
                return Err(String::new().into());
            }
            if self.retry.swap(false, Ordering::SeqCst) {
                (since, attempt) = (Instant::now(), 0);
            }
            let named = announced && !unanswered;
            let e = match self.connect(true, named) {
                Ok(c) => return Ok(c),
                Err(e) => e,
            };
            let text = e.to_string();
            log!("reconnect failed: {text}");
            attempt += 1;
            // Once: a key that fails right after the user unlocked it will go on failing.
            if text.starts_with(viewer::KEY_UNAVAILABLE) && !std::mem::replace(&mut unlocked, true) {
                self.locked.store(true, Ordering::SeqCst);
            }
            if self.locked() {
                continue;
            }
            unanswered |= text == viewer::HELLO_UNANSWERED;
            // Turned away without the instance: the host knows instances after all,
            // and the live session may be ours. Named, the next try can take it back.
            let name_again = announced && !named && text.starts_with(viewer::REFUSED);
            if name_again {
                unanswered = false;
            }
            if !(name_again || viewer::retryable(&e)) || since.elapsed() >= viewer::RECONNECT_FOR {
                return Err(e);
            }
            unlocked = false;
            self.emit(Event::Status(RECONNECTING, text));
        }
    }

    /// One connection, until it ends: how and why.
    fn run(&self, conn: Connection) -> (EndKind, String) {
        let Connection { stream, pulse, mut reader, mut writer, width, height, flags, host_name, monitors, monitor, .. } = conn;
        if self.stopped() || self.locked() {
            let _ = stream.shutdown(Shutdown::Both);
            return (EndKind::Closed, String::new());
        }
        self.flags.store(flags, Ordering::SeqCst);
        self.unacked.store(u64::MAX, Ordering::SeqCst);
        let out = Arc::new(OutQueue::new(flags));
        let ender = stream.try_clone();
        {
            let mut s = lock(&self.stream);
            *s = Some(stream);
            self.retry.store(false, Ordering::SeqCst);
        }
        *lock(&self.out) = Some(out.clone());
        // `close` or `CMD_LOCK` may have run between the check above and the stream being kept here.
        if self.stopped() || self.locked() {
            if let Some(s) = lock(&self.stream).take() {
                let _ = s.shutdown(Shutdown::Both);
            }
            *lock(&self.out) = None;
            return (EndKind::Closed, String::new());
        }
        self.point(|input, view, _| {
            input.reset();
            input.remote_size(view, width as f32, height as f32);
        });
        self.emit(Event::Hello { flags, width: width as u16, height: height as u16, monitor, monitors: monitors.len() as u8, name: host_name });
        let mut max_tex = self.fit_screen(width, height);

        let writer_thread = {
            let out = out.clone();
            std::thread::Builder::new().name("send".into()).spawn(move || -> Result<()> {
                loop {
                    let m = match out.next(Duration::from_secs(60)) {
                        Next::Msg(m) => m,
                        Next::Idle => continue,
                        Next::Closed => return Ok(()),
                    };
                    let mut b = Vec::with_capacity(16);
                    m.encode(&mut b);
                    if let Err(e) = writer.send(&b) {
                        out.close();
                        return Err(e);
                    }
                }
            })
        };
        let silent = AtomicBool::new(false);
        let r = std::thread::scope(|s| {
            let watching = std::thread::Builder::new().name("link".into()).spawn_scoped(s, || {
                let quiet = |q: Option<u64>| {
                    self.quiet.store(q.is_some(), Ordering::SeqCst);
                    self.emit(Event::Quiet(q.unwrap_or(0) as u32));
                };
                if viewer::watch(&out, &pulse, flags, quiet) {
                    silent.store(true, Ordering::SeqCst);
                    if let Ok(s) = &ender {
                        let _ = s.shutdown(Shutdown::Both);
                    }
                }
            });
            let r = match (writer_thread, watching) {
                (Ok(_), Ok(_)) => viewer::saving(
                    |files| self.save(&out, files),
                    |files| {
                        let r = self.read(&mut reader, &out, (width, height), &pulse, &mut max_tex, files);
                        // The writer and the watch end now. The session's end is told once the
                        // files that arrived are saved.
                        out.close();
                        r
                    },
                )
                .unwrap_or_else(|e| Err(fatal(e.into()))),
                (Err(e), _) | (_, Err(e)) => Err(fatal(e.into())),
            };
            // Also without a reader.
            out.close();
            r
        });
        if let Some(s) = lock(&self.stream).take() {
            let _ = s.shutdown(Shutdown::Both);
        }
        *lock(&self.out) = None;
        // The host said nothing about these.
        let sent = std::mem::take(&mut lock(&self.uploads).sent);
        for name in sent.into_values() {
            self.file_failed(FILE_SENT, name, LOST);
        }
        let stalled = out.stalled();
        // The silence was too long for the watch, or for the user (`CMD_RETRY`).
        let mut given_up = silent.into_inner();
        if self.quiet.swap(false, Ordering::SeqCst) {
            given_up |= self.retry.load(Ordering::SeqCst);
            self.emit(Event::Quiet(0));
        }
        match r {
            Ok(()) => (EndKind::Closed, "the host closed the connection".into()),
            Err((EndKind::Fatal, e)) => (EndKind::Fatal, e.to_string()),
            Err(_) if stalled => (EndKind::Network, viewer::STALLED.into()),
            Err(_) if given_up => (EndKind::Network, viewer::SILENT.into()),
            Err((kind, e)) => {
                let reason = if kind == EndKind::Closed { "the host closed the connection".into() } else { e.to_string() };
                (kind, reason)
            }
        }
    }

    /// Asks the host for a smaller picture if this one (`w`x`h`, as sent at the current scale) is
    /// more than the phone takes; returns the texture size limit it went by (0: not known yet).
    fn fit_screen(&self, w: usize, h: usize) -> usize {
        let max_tex = self.screen.max_texture.load(Ordering::SeqCst).max(0) as usize;
        let current = lock(&self.opts).downscale.clamp(1, 4) as usize;
        // The host's full size, as far as this picture tells it.
        let (fw, fh) = (w * current, h * current);
        let fits = |n: usize| (fw / n) * (fh / n) <= MAX_PIXELS && (max_tex == 0 || (fw / n <= max_tex && fh / n <= max_tex));
        if fits(current) {
            return max_tex;
        }
        let n = (current + 1..=4).find(|&n| fits(n)).unwrap_or(4);
        if n > current {
            log!("the remote screen ({w}x{h}) is too large for this phone; asking for 1/{n}");
            lock(&self.opts).downscale = n as u8;
            self.send(ClientMsg::Set { key: SET_DOWNSCALE, value: n as u32 });
            // Java shows the scale in effect.
            self.emit(Event::State(SET_DOWNSCALE, n as u32));
        }
        max_tex
    }

    /// The thread that saves the files the host sends. Those still arriving when the user ends
    /// the session are not waited for.
    fn save(&self, out: &OutQueue, files: &Backlog<Arrived>) {
        // What is not complete is deleted when dropped.
        let mut downloads: HashMap<u32, files::Incoming> = HashMap::new();
        while let Some(m) = files.take().filter(|_| !self.stopped()) {
            match m {
                Arrived::Begin { id, size, name } => self.download_begin(&mut downloads, id, size, &name),
                Arrived::Data { id, data } => {
                    self.download_data(&mut downloads, id, &data);
                    out.data_done();
                }
                Arrived::End { id, sha256 } => self.download_end(&mut downloads, id, &sha256),
            }
        }
        if !downloads.is_empty() {
            for (_, f) in downloads.drain() {
                self.file_failed(FILE_RECEIVED, f.name.clone(), LOST);
            }
            self.download_progress(&downloads);
        }
    }

    /// Reads the host's messages until the connection ends.
    fn read(
        &self,
        reader: &mut channel::RecordReader<viewer::Heard>,
        out: &OutQueue,
        mut size: (usize, usize),
        pulse: &Pulse,
        max_tex: &mut usize,
        files: &Backlog<Arrived>,
    ) -> std::result::Result<(), ReadEnd> {
        let mut dec = TileDecoder::new().map_err(fatal)?;
        let mut sound = lock(&self.opts).audio.then(AudioReceiver::default);
        let mut sound_warned = false;
        // Whether this connection has shown a picture yet, and whether the host cannot show one.
        let (mut pictured, mut blocked) = (false, false);
        let (mut frames, mut bytes) = (0u64, 0u64);
        let mut meter = RateMeter::new(Instant::now());
        let r = (|| -> std::result::Result<(), ReadEnd> {
            loop {
                let rec = reader.recv().map_err(|e| (viewer::classify_link_error(&e), e))?;
                bytes += rec.len() as u64 + 20;
                match ServerMsg::decode(rec).map_err(fatal)? {
                    ServerMsg::Tiles(p) => {
                        let hdr = codec::parse_header(p).map_err(fatal)?;
                        // The renderer learns the GPU's texture limit only once it has a surface.
                        let known = self.screen.max_texture.load(Ordering::SeqCst).max(0) as usize;
                        if (hdr.width, hdr.height) != size || known != *max_tex {
                            if (hdr.width, hdr.height) != size {
                                size = (hdr.width, hdr.height);
                                self.point(|input, view, _| input.remote_size(view, hdr.width as f32, hdr.height as f32));
                            }
                            *max_tex = self.fit_screen(hdr.width, hdr.height);
                        }
                        if hdr.width * hdr.height <= MAX_PIXELS
                            && dec.apply(p, &self.screen.fb, || true, |_| {}).map_err(fatal)?.is_some_and(|u| u.shown)
                        {
                            self.renderer.redraw();
                            if !std::mem::replace(&mut pictured, true) {
                                self.emit(Event::Status(CONNECTED, String::new()));
                            }
                            if std::mem::take(&mut blocked) {
                                self.emit(Event::Blocked(false));
                            }
                        }
                        if hdr.last {
                            frames += 1;
                            // Under the lock `CMD_RESUME` changes `paused` under: a frame noted after
                            // it had looked would be acknowledged at some later return, long out of
                            // date, and the host would hold its frames back.
                            let held = lock(&self.held_clipboard);
                            if self.paused.load(Ordering::SeqCst) {
                                self.unacked.store(hdr.frame as u64, Ordering::SeqCst);
                            } else {
                                drop(held);
                                out.send(ClientMsg::Ack(hdr.frame));
                            }
                        }
                    }
                    ServerMsg::Cursor(c) => {
                        self.point(|_, _, pointer| pointer.shape = c);
                        self.emit(Event::Cursor(c));
                    }
                    ServerMsg::Clipboard(t) => {
                        let t = native_lines(t);
                        if lock(&self.opts).clipboard {
                            // Out of sight it waits: it must not replace what the user copies in another
                            // app meanwhile. `CMD_RESUME` changes `paused` under the same lock.
                            let mut held = lock(&self.held_clipboard);
                            if self.paused.load(Ordering::SeqCst) {
                                *held = Some(t);
                            } else {
                                drop(held);
                                self.emit(Event::Clipboard(t));
                            }
                        }
                    }
                    ServerMsg::Notice(t) => {
                        if t == SCREEN_BLOCKED {
                            blocked = true;
                            self.emit(Event::Blocked(true));
                        } else {
                            // It may announce the end of the session.
                            let text = printable(&t);
                            *lock(&self.last_notice) = Some((Instant::now(), text.clone()));
                            self.emit(Event::Notice(known(&text), text));
                        }
                    }
                    ServerMsg::Audio { rate, channels, codec, data, .. } => {
                        // Only sound that is asked for, from a host that offers it: turned off here,
                        // it stops whether or not the host stops sending it.
                        if !lock(&self.opts).audio || self.flags.load(Ordering::SeqCst) & F_AUDIO == 0 {
                            sound = None;
                        } else if let Some(s) = sound.as_mut()
                            && !self.paused.load(Ordering::SeqCst)
                            && let Err(e) = s.play(rate, channels, codec, data)
                            && !std::mem::replace(&mut sound_warned, true)
                        {
                            log!("cannot play the host's sound: {e}");
                        }
                    }
                    ServerMsg::State { key, value } => {
                        if matches!(key, SET_AUDIO | SET_PRIVACY) {
                            // Sound and the privacy screen stay the user's choice, as in the Windows
                            // viewer: the host may confirm or end them, never start them.
                            let asked = {
                                let mut o = lock(&self.opts);
                                let wanted = if key == SET_AUDIO { &mut o.audio } else { &mut o.privacy };
                                let asked = *wanted;
                                *wanted &= value != STATE_UNAVAILABLE;
                                asked
                            };
                            if key == SET_AUDIO {
                                if asked && value != 0 && value != STATE_UNAVAILABLE {
                                    // A repeated "on" keeps what plays.
                                    sound.get_or_insert_with(AudioReceiver::default);
                                } else {
                                    sound = None;
                                }
                            }
                            if !asked && value != 0 {
                                // Nor is Java told that what nobody asked for is unavailable: a host
                                // could have it show that as often as it likes.
                                if value != STATE_UNAVAILABLE {
                                    out.send(ClientMsg::Set { key, value: 0 });
                                }
                                continue;
                            }
                        }
                        self.emit(Event::State(key, value));
                    }
                    ServerMsg::Pong(t) => pulse.pong(t),
                    m @ (ServerMsg::FileBegin { .. } | ServerMsg::FileData { .. } | ServerMsg::FileEnd { .. }) => {
                        files.leave(m).map_err(fatal)?
                    }
                    ServerMsg::FileTaken(count) => out.taken(count),
                    ServerMsg::FileResult { id, ok, message } => {
                        if let Some(name) = lock(&self.uploads).sent.remove(&id) {
                            self.emit(Event::FileDone { kind: FILE_SENT, ok, name, detail: printable(&message) });
                        }
                    }
                    _ => {}
                }
                // Away, sound stops at once: a quiet host sends no sound at all, so this cannot wait
                // for the next packet. (The next one played reopens the output.)
                if self.paused.load(Ordering::SeqCst)
                    && let Some(s) = sound.as_mut()
                {
                    s.stop();
                }
                if let Some((fps, mbps)) = meter.update(Instant::now(), frames, bytes) {
                    self.emit(Event::Stats(viewer::stats_text(pulse.rtt_ms(), fps, mbps)));
                }
            }
        })();
        if blocked {
            self.emit(Event::Blocked(false));
        }
        r
    }

    /// The host starts sending a file: taken only if it was asked for.
    fn download_begin(&self, downloads: &mut HashMap<u32, files::Incoming>, id: u32, size: u64, name: &str) {
        let Some(dir) = self.incoming.as_ref().filter(|_| self.files_allowed()) else { return };
        if downloads.contains_key(&id) || downloads.len() >= MAX_DOWNLOADS {
            log!("ignored a file from the host: too many transfers at once");
            return;
        }
        if lock(&self.pull).begin(self.ms()).is_none() {
            log!("ignored a file the host sent without being asked");
            if lock(&self.pull).tell_refused() {
                self.emit(Event::FileDone { kind: FILE_TOO_LATE, ok: false, name: String::new(), detail: String::new() });
            }
            return;
        }
        // Saved and shown without bidi tricks (`a\u{202e}fdp.exe`).
        let name: String = name.chars().filter(|&c| !deceptive(c)).collect();
        let name = name.trim();
        match files::Incoming::begin(dir, id, size, name) {
            Ok(inc) => {
                downloads.insert(id, inc);
                self.download_progress(downloads);
            }
            Err(e) => self.file_failed(FILE_RECEIVED, name.to_string(), e),
        }
    }

    fn download_data(&self, downloads: &mut HashMap<u32, files::Incoming>, id: u32, data: &[u8]) {
        let Some(inc) = downloads.get_mut(&id) else { return };
        lock(&self.pull).progress(self.ms());
        if let Err(e) = inc.write(data) {
            let name = inc.name.clone();
            downloads.remove(&id);
            self.file_failed(FILE_RECEIVED, name, e);
        }
        self.download_progress(downloads);
    }

    fn download_end(&self, downloads: &mut HashMap<u32, files::Incoming>, id: u32, sha256: &[u8; 32]) {
        let Some(inc) = downloads.remove(&id) else { return };
        let name = inc.name.clone();
        let done = match inc.finish(sha256) {
            Ok(path) => {
                let saved = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(name);
                Event::FileDone { kind: FILE_RECEIVED, ok: true, name: saved, detail: path.to_string_lossy().into_owned() }
            }
            Err(e) => Event::FileDone { kind: FILE_RECEIVED, ok: false, name, detail: e.to_string() },
        };
        // Counted from here: the storage may have taken long to have it for good.
        lock(&self.pull).progress(self.ms());
        self.emit(done);
        self.download_progress(downloads);
    }

    fn download_progress(&self, downloads: &HashMap<u32, files::Incoming>) {
        let e = match downloads.values().next() {
            Some(i) => Event::Transfer { up: false, done: i.received(), total: i.size, name: i.name.clone() },
            None => Event::Transfer { up: false, done: 0, total: 0, name: String::new() },
        };
        self.emit(e);
    }

    fn file_failed(&self, kind: u8, name: String, why: impl std::fmt::Display) {
        self.emit(Event::FileDone { kind, ok: false, name, detail: why.to_string() });
    }

    /// Queues `file` to be sent as `name`.
    pub fn send_file(self: &Arc<Self>, file: File, name: String) -> Result<()> {
        if !self.files_allowed() {
            return Err("this host takes no files from this viewer".into());
        }
        let mut u = lock(&self.uploads);
        u.queue.push_back((file, name));
        if !u.running {
            let me = self.clone();
            if let Err(e) = std::thread::Builder::new().name("upload".into()).spawn(move || me.uploader()) {
                // Nothing would send it, nor close the file.
                u.queue.clear();
                return Err(e.into());
            }
            u.running = true;
        }
        Ok(())
    }

    fn uploader(&self) {
        loop {
            let (file, name, id) = {
                let mut u = lock(&self.uploads);
                let Some((file, name)) = u.queue.pop_front() else {
                    u.running = false;
                    drop(u);
                    self.emit(Event::Transfer { up: true, done: 0, total: 0, name: String::new() });
                    return;
                };
                u.next_id = u.next_id.wrapping_add(1).max(1);
                (file, name, u.next_id)
            };
            // As the system's picker named it: shown without control or bidi tricks (a name with
            // them is not sent at all, `Outgoing`).
            let shown = printable(&name);
            match self.upload(file, name, id) {
                Ok(true) => {}
                Ok(false) => {
                    // The connection is gone: what waits is not sent either.
                    let left: Vec<String> = lock(&self.uploads).queue.drain(..).map(|(_, n)| printable(&n)).collect();
                    for n in std::iter::once(shown).chain(left) {
                        self.file_failed(FILE_SENT, n, LOST);
                    }
                }
                Err(e) => self.file_failed(FILE_SENT, shown, e),
            }
        }
    }

    /// Sends one file in bulk messages. Ok(false): no connection, or it ended meanwhile and the
    /// file is not among those `run` tells of then (`Uploads::sent`).
    fn upload(&self, file: File, name: String, id: u32) -> Result<bool> {
        let mut f = files::Outgoing::from_file(file, name, id)?;
        let Some(out) = lock(&self.out).clone() else { return Ok(false) };
        let (name, size) = (f.name.clone(), f.size);
        self.emit(Event::Transfer { up: true, done: 0, total: size, name: name.clone() });
        if !out.send_bulk(ClientMsg::FileBegin { id, size, name: name.clone() }) {
            return Ok(false);
        }
        // Registered before the data goes out, so a fast FileResult finds it.
        {
            let mut u = lock(&self.uploads);
            if u.sent.len() >= 1024 {
                u.sent.clear();
            }
            u.sent.insert(id, name.clone());
        }
        let mut buf = Vec::new();
        let r = (|| -> Result<bool> {
            while f.next_chunk(&mut buf)? {
                if !out.send_data(id, &buf) {
                    return Ok(false);
                }
                self.emit(Event::Transfer { up: true, done: f.sent(), total: size, name: name.clone() });
            }
            Ok(true)
        })();
        crate::util::wipe(&mut buf);
        if matches!(r, Ok(true)) && out.send_bulk(ClientMsg::FileEnd { id, sha256: f.finish() }) {
            return Ok(true);
        }
        // Whoever takes it out of there tells of it: here, or `run` when the connection has ended.
        if lock(&self.uploads).sent.remove(&id).is_none() {
            return Ok(true);
        }
        if r.is_err() {
            // Make the host discard what it has (the checksum cannot match), quietly.
            out.send_bulk(ClientMsg::FileEnd { id, sha256: [0; 32] });
        }
        r.map(|_| false)
    }

    /// Lets `f` at the input, the view and the pointer, and has the screen drawn again if what
    /// shows of them changed.
    fn point<T>(&self, f: impl FnOnce(&mut Input, &mut View, &mut Pointer) -> T) -> T {
        let mut input = lock(&self.input);
        let mut view = lock(&self.screen.view);
        let mut pointer = lock(&self.screen.pointer);
        let drawn = |p: &Pointer| p.drawn.then_some((p.shape, p.at));
        let before = (view.clone(), drawn(&pointer));
        let r = f(&mut input, &mut view, &mut pointer);
        // On a whole pixel, as the host has it.
        let (x, y) = input.touch.pointer();
        pointer.at = (x.round(), y.round());
        if before != (view.clone(), drawn(&pointer)) {
            self.renderer.redraw();
        }
        r
    }

    fn act(&self, actions: Vec<Action>) {
        if self.is_view_only() {
            return;
        }
        for a in actions {
            match a {
                Action::Haptic => self.emit(Event::Haptic),
                Action::Move(x, y) => self.send(ClientMsg::MouseMove { x, y }),
                Action::Button(button, down) => self.send(ClientMsg::MouseButton { button, down }),
                Action::Wheel { delta, horizontal } => self.send(ClientMsg::Wheel { delta, horizontal }),
            }
        }
    }

    /// A touch: `kind` 0 down, 1 move, 2 up, 3 cancel. Returns in how many ms `tick` is to be
    /// called, unless another touch comes first (0: not at all).
    pub fn touch(&self, kind: i32, id: i32, x: f32, y: f32, t: u64) -> i32 {
        if !(x.is_finite() && y.is_finite()) {
            return 0;
        }
        self.gesture(t, |touch, view, pointer| {
            pointer.drawn = true;
            touch.link = pointer.shape == Cursor::Hand;
            match kind {
                0 => touch.down(view, id, x, y, t),
                1 => touch.moved(view, id, x, y, t),
                2 => touch.up(view, id, t),
                _ => touch.cancel(),
            }
        })
    }

    /// Time passing for the gestures; returns what `touch` does.
    pub fn tick(&self, t: u64) -> i32 {
        self.gesture(t, |touch, view, _| touch.tick(view, t))
    }

    fn gesture(&self, t: u64, f: impl FnOnce(&mut Touch, &mut View, &mut Pointer) -> Vec<Action>) -> i32 {
        let (actions, due) = self.point(|input, view, pointer| (f(&mut input.touch, view, pointer), input.touch.due(t)));
        self.act(actions);
        due.map_or(0, |ms| ms as i32)
    }

    /// A mouse (or touchpad): `kind` 0 moved, 1 buttons changed, 2 scrolled. `buttons` are
    /// MotionEvent's button bits; scrolling is in notches.
    pub fn mouse(&self, kind: i32, x: f32, y: f32, buttons: i32, v: f32, h: f32) {
        if !(x.is_finite() && y.is_finite()) {
            return;
        }
        let actions = self.point(|input, view, pointer| {
            // A trackpad tap's held button, or a touch gesture under way, ends with the mouse (or
            // stylus) taking over: it would drag to where that points.
            let mut actions = input.touch.cancel();
            let (rx, ry) = view.to_remote(x, y);
            input.touch.set_pointer(view, rx, ry);
            pointer.drawn = false;
            actions.push(Action::Move(rx.round() as u16, ry.round() as u16));
            if kind == 1 {
                // BUTTON_PRIMARY, SECONDARY, TERTIARY, BACK, FORWARD.
                const MAP: [(i32, u8); 5] = [(1, BTN_LEFT), (2, BTN_RIGHT), (4, BTN_MIDDLE), (8, BTN_X1), (16, BTN_X2)];
                for (bit, b) in MAP {
                    if (buttons ^ input.buttons) & bit != 0 {
                        actions.push(Action::Button(b, buttons & bit != 0));
                    }
                }
                input.buttons = buttons;
            }
            if kind == 2 && v.is_finite() && h.is_finite() {
                let wheel = &mut input.wheel;
                wheel.0 += h * 120.0;
                wheel.1 += v * 120.0;
                for (acc, horizontal) in [(&mut wheel.1, false), (&mut wheel.0, true)] {
                    let whole = acc.trunc();
                    if whole != 0.0 {
                        *acc -= whole;
                        actions.push(Action::Wheel { delta: whole.clamp(-30_000.0, 30_000.0) as i16, horizontal });
                    }
                }
            }
            actions
        });
        self.act(actions);
    }

    /// A key (Linux evdev code, as `KeyEvent.getScanCode()` gives and the app's keyboard sends).
    pub fn key(&self, evdev: i32, down: bool) {
        if self.is_view_only() {
            return;
        }
        let Some((vk, scan, ext)) = u16::try_from(evdev).ok().and_then(keymap::from_evdev) else { return };
        let flags = if ext { KEY_EXTENDED } else { 0 } | if down { 0 } else { KEY_UP };
        self.send(ClientMsg::Key { vk, scan, flags });
    }

    /// A setting (`SET_*`); kept for reconnects too.
    pub fn set(&self, key: u8, value: u32) {
        if key == SET_PRIVACY && self.is_view_only() {
            return;
        }
        let value = {
            let mut o = lock(&self.opts);
            match key {
                SET_QUALITY if value <= QUALITY_LOW => {
                    o.quality = value as u8;
                    value
                }
                SET_DOWNSCALE => {
                    o.downscale = value.clamp(1, 4) as u8;
                    o.downscale as u32
                }
                SET_MONITOR if value <= MONITOR_ALL as u32 => {
                    o.monitor = value as u8;
                    value
                }
                SET_AUDIO => {
                    o.audio = value == 1;
                    o.audio as u32
                }
                SET_PRIVACY => {
                    o.privacy = value == 1;
                    o.privacy as u32
                }
                _ => return,
            }
        };
        self.send(ClientMsg::Set { key, value });
    }

    pub fn command(&self, cmd: i32) {
        let view_only = self.is_view_only();
        match cmd {
            CMD_SAS if !view_only => self.send(ClientMsg::Sas),
            CMD_REFRESH => self.send(ClientMsg::Refresh),
            CMD_RELEASE_ALL => {
                lock(&self.input).reset();
                if !view_only {
                    self.send(ClientMsg::ReleaseAll);
                }
            }
            CMD_PAUSE => {
                self.paused.store(true, Ordering::SeqCst);
                lock(&self.input).reset();
                if !view_only {
                    self.send(ClientMsg::ReleaseAll);
                }
            }
            CMD_RESUME => {
                let (held, f) = {
                    let mut held = lock(&self.held_clipboard);
                    self.paused.store(false, Ordering::SeqCst);
                    (held.take(), self.unacked.swap(u64::MAX, Ordering::SeqCst))
                };
                if f != u64::MAX {
                    self.send(ClientMsg::Ack(f as u32));
                }
                if let Some(t) = held {
                    self.emit(Event::Clipboard(t));
                }
                self.renderer.redraw();
            }
            CMD_RESET_VIEW => {
                lock(&self.screen.view).reset();
                self.renderer.redraw();
            }
            CMD_PULL if self.files_allowed() => {
                lock(&self.pull).request(self.ms());
                self.send(ClientMsg::FilePull);
            }
            CMD_LOCK => {
                self.retry.store(false, Ordering::SeqCst);
                self.locked.store(true, Ordering::SeqCst);
                self.disconnect();
                self.blank();
                self.wake();
            }
            CMD_RETRY => {
                self.locked.store(false, Ordering::SeqCst);
                let stream = lock(&self.stream);
                if stream.is_none() || self.quiet.load(Ordering::SeqCst) {
                    self.retry.store(true, Ordering::SeqCst);
                    if let Some(s) = stream.as_ref() {
                        let _ = s.shutdown(Shutdown::Both);
                    }
                }
                drop(stream);
                self.wake();
            }
            CMD_TRACKPAD | CMD_DIRECT => {
                let mut input = lock(&self.input);
                input.reset();
                input.touch.mode = if cmd == CMD_TRACKPAD { Mode::Trackpad } else { Mode::Direct };
                drop(input);
                if !view_only {
                    self.send(ClientMsg::ReleaseAll);
                }
                self.renderer.redraw();
            }
            _ => {}
        }
    }

    /// Text from the phone's keyboard app, for a host that types it (`F_TEXT`); in pieces of at
    /// most `MAX_TEXT` bytes.
    pub fn text(&self, text: &str) {
        if self.is_view_only() || self.flags.load(Ordering::SeqCst) & F_TEXT == 0 {
            return;
        }
        let mut rest = text;
        while !rest.is_empty() {
            let mut end = rest.len().min(MAX_TEXT);
            while !rest.is_char_boundary(end) {
                end -= 1;
            }
            self.send(ClientMsg::Text(rest[..end].to_string()));
            rest = &rest[end..];
        }
    }

    pub fn clipboard(&self, text: String) {
        if lock(&self.opts).clipboard && !self.is_view_only() && self.flags.load(Ordering::SeqCst) & F_CLIPBOARD != 0 && text.len() <= MAX_CLIPBOARD {
            self.send(ClientMsg::Clipboard(text));
        }
    }

    pub fn surface_size(&self, w: i32, h: i32) {
        if w <= 0 || h <= 0 {
            return;
        }
        self.point(|input, view, _| {
            let (x, y) = input.touch.pointer();
            // Not where the user has moved the picture away from it, to read something else.
            let seen = view.shows(x, y);
            view.set_surface(w as f32, h as f32);
            if seen {
                view.follow(x, y, FOLLOW_MARGIN_DP * self.screen.density);
            }
        });
        self.renderer.redraw();
    }

    /// A keyboard covers `px` pixels at the bottom of the surface (0: it went away). The pointer
    /// is brought into sight above it.
    pub fn inset(&self, px: i32) {
        self.point(|input, view, _| {
            let (x, y) = input.touch.pointer();
            view.set_inset(px.max(0) as f32);
            view.follow(x, y, FOLLOW_MARGIN_DP * self.screen.density);
        });
    }
}
