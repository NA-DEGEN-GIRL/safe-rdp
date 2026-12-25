//! Portable viewer plumbing: resolving the host, connecting, authenticating and the hello
//! exchange (used by the platform viewers and by `probe`), plus the session helpers the
//! platform viewers share: a prioritised send queue, decoding pictures into the framebuffer,
//! watching the link, the reconnect policy and link statistics.

// The Windows viewer uses all of it; the X11 and Android viewers each leave some parts unused.
#![cfg_attr(not(windows), allow(dead_code))]

use crate::channel::{self, Deadline, Psk, RecordReader, RecordWriter};
use crate::codec::{self, Decoder, Rect};
use crate::flow::{Backlog, Bulk, Closes, PLAIN_CHUNK};
use crate::platform::mem::LockedBuf;
use crate::proto::*;
use crate::util::{Error, Result};
use crate::{bail, log};
use std::collections::VecDeque;
use std::io::Read;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LockResult, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

pub struct ViewerOptions {
    pub fullscreen: bool,
    pub clipboard: bool,
    pub view_only: bool,
    /// Allow local screenshot/recording tools to capture the viewer window.
    pub allow_capture: bool,
    /// Ask the host for 1/N resolution (1 = full).
    pub downscale: u8,
    /// `proto::QUALITY_*`, or `proto::QUALITY_DEFAULT` for the host's choice.
    pub quality: u8,
    /// Zero-based monitor index, `proto::MONITOR_ALL` or `proto::MONITOR_DEFAULT`.
    pub monitor: u8,
    /// Play the host's audio.
    pub audio: bool,
    /// Ask the host to blank its screen and block local input while connected.
    pub privacy: bool,
    /// Identifies a viewer that reconnects automatically to the host, the same for all its
    /// connections (`new_instance`); 0 for a viewer that never does. Only a host that announces
    /// `F_INSTANCE` learns it (an older one ends the session on it, after replacing its viewer):
    /// `connect` names the session after the hellos, unless `instance_in_hello`.
    pub instance: u64,
    /// This connection is an automatic reconnect: the host lets it take over only a session of
    /// the same `instance`, and turns it away while another viewer's session is live.
    pub reconnect: bool,
    /// The hello carries `instance`, so that a reconnect can take back its own session: only
    /// for a host that announced `F_INSTANCE` (see `HELLO_UNANSWERED`).
    pub instance_in_hello: bool,
}

impl Default for ViewerOptions {
    fn default() -> Self {
        ViewerOptions {
            fullscreen: false,
            clipboard: false,
            view_only: false,
            allow_capture: false,
            downscale: 1,
            quality: QUALITY_DEFAULT,
            monitor: MONITOR_DEFAULT,
            audio: false,
            privacy: false,
            instance: 0,
            reconnect: false,
            instance_in_hello: false,
        }
    }
}

/// A random, non-zero `ViewerOptions::instance`.
pub fn new_instance() -> Result<u64> {
    let mut b = [0u8; 8];
    crate::crypto::random(&mut b)?;
    Ok(u64::from_le_bytes(b).max(1))
}

/// Start of the error for a connection the host turned away (an automatic reconnect while
/// another viewer's session is live); the host's reason follows. Trying again would not help.
pub const REFUSED: &str = "refused by the host: ";

/// Error for a connection the host closed without answering a hello that carried the instance
/// (`ViewerOptions::instance_in_hello`). A host from before `F_INSTANCE` does that (one may have
/// taken the place of the host that announced it): the next attempt should leave the instance out.
pub const HELLO_UNANSWERED: &str = "the host closed the connection without answering the hello";

/// How long the handshake and the host's first message may take in all, however slowly the
/// host sends: its own deadline for the handshake and the hello, and as long again for the time
/// it may wait for the session it replaces to let go of the screen.
const FIRST_ANSWER: Duration = Duration::from_secs(20);
/// Each read and write of a session may wait this long.
const IO_TIMEOUT: Duration = Duration::from_secs(30);
/// The longest first message from a host: its hello (with 255 monitors and a 255-byte name) or
/// the notice that turns this viewer away.
const MAX_FIRST: usize = {
    let hello = 1 + 2 + 2 + 4 + 1 + 1 + 255 * 12 + 1 + 255;
    let notice = 1 + 4096;
    if hello > notice { hello } else { notice }
};

/// Largest remote screen accepted (64 Mpx, 256 MiB as BGRA), bounding what a host can make a
/// viewer allocate and scan.
pub const MAX_PIXELS: usize = 64 << 20;

/// Rejects an empty remote screen or one larger than `MAX_PIXELS`.
pub fn check_screen_size(width: usize, height: usize) -> Result<()> {
    if width == 0 || height == 0 {
        bail!("host reported an empty screen");
    }
    if width * height > MAX_PIXELS {
        bail!("the host's screen ({width}x{height}) is too large");
    }
    Ok(())
}

/// An authenticated session, after the hello exchange.
pub struct Connection {
    /// Host name (`proto::printable`), monitors and the monitor being shown, from the host's hello.
    pub host_name: String,
    pub monitors: Vec<MonitorInfo>,
    pub monitor: u8,
    pub addr: SocketAddr,
    pub stream: TcpStream,
    pub pulse: Arc<Pulse>,
    pub reader: RecordReader<Heard>,
    pub writer: RecordWriter<TcpStream>,
    pub width: usize,
    pub height: usize,
    pub flags: u32,
}

/// Resolves `host`, `host:port`, an IP literal or a MagicDNS name; prefers Tailscale addresses.
pub fn resolve(target: &str) -> Result<SocketAddr> {
    let with_port = if target.parse::<SocketAddr>().is_ok()
        || target.rsplit_once(':').is_some_and(|(h, p)| !h.contains(':') && p.parse::<u16>().is_ok())
    {
        target.to_string()
    } else if target.contains(':') {
        format!("[{target}]:{DEFAULT_PORT}")
    } else {
        format!("{target}:{DEFAULT_PORT}")
    };
    let addrs: Vec<SocketAddr> = with_port.to_socket_addrs().map_err(|e| format!("cannot resolve {target}: {e}"))?.collect();
    addrs
        .iter()
        .find(|a| crate::net::is_tailscale(a.ip()))
        .or(addrs.first())
        .copied()
        .ok_or_else(|| Error::msg(format!("{target} has no addresses")))
}

pub fn connect<P: Psk + ?Sized>(target: &str, opts: &ViewerOptions, psk: &P) -> Result<Connection> {
    let addr = resolve(target)?;
    if !crate::net::is_tailscale(addr.ip()) && !addr.ip().is_loopback() {
        log!("warning: {addr} is not a Tailscale address; traffic is still end-to-end encrypted");
    }
    log!("connecting to {addr}...");
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(10)).map_err(|e| format!("cannot connect to {addr}: {e}"))?;
    greet(stream, addr, opts, psk, Instant::now() + FIRST_ANSWER)
}

/// Authenticates a connection and exchanges the hellos, by `until` however slowly the host
/// sends. A first message longer than any the host may send is refused before anything is
/// allocated for it.
fn greet<P: Psk + ?Sized>(stream: TcpStream, addr: SocketAddr, opts: &ViewerOptions, psk: &P, until: Instant) -> Result<Connection> {
    stream.set_nodelay(true)?;
    let keys = channel::client_handshake(&mut Deadline { s: &stream, until }, psk)?;

    let mut reader = RecordReader::new(Deadline { s: &stream, until }, keys.recv);
    let mut writer = RecordWriter::new(Deadline { s: &stream, until }, keys.send);
    let mut hello = Vec::new();
    // Every viewer decodes with `TileDecoder` and sends with `OutQueue`.
    let mut flags = HELLO_COPY | HELLO_FILE_FLOW;
    if opts.audio {
        flags |= HELLO_AUDIO;
    }
    if opts.privacy {
        flags |= HELLO_PRIVACY;
    }
    if opts.reconnect {
        flags |= HELLO_RECONNECT;
    }
    let instance = if opts.instance_in_hello { opts.instance } else { 0 };
    ClientMsg::Hello { downscale: opts.downscale, quality: opts.quality, monitor: opts.monitor, flags, instance }.encode(&mut hello);
    writer.send(&hello)?;
    let first = reader.recv_max(MAX_FIRST).map_err(|e| match e.to_string().as_str() {
        channel::CLOSED if instance != 0 => Error::msg(HELLO_UNANSWERED),
        _ => e,
    })?;
    let (width, height, flags, monitor, monitors, host_name) = match ServerMsg::decode(first)? {
        ServerMsg::Hello { width, height, flags, monitor, monitors, name } => {
            (width as usize, height as usize, flags, monitor, monitors, printable(&name))
        }
        // Turned away, with the reason in place of a hello.
        ServerMsg::Notice(text) => bail!("{REFUSED}{}", printable(&text)),
        _ => bail!("unexpected first message from host"),
    };
    check_screen_size(width, height)?;
    // Each of the session's reads and writes may wait `IO_TIMEOUT`, not what is left of the
    // deadline: set on every handle (Windows keeps timeouts per handle, Linux per socket).
    let session = |s: TcpStream| -> Result<TcpStream> {
        s.set_read_timeout(Some(IO_TIMEOUT))?;
        s.set_write_timeout(Some(IO_TIMEOUT))?;
        Ok(s)
    };
    let pulse = Arc::new(Pulse::default());
    let reader = reader.with_reader(Heard { s: session(stream.try_clone()?)?, pulse: pulse.clone() });
    let mut writer = writer.with_writer(session(stream.try_clone()?)?);
    let stream = session(stream)?;
    if opts.instance != 0 && instance == 0 && flags & F_INSTANCE != 0 {
        let mut named = Vec::new();
        ClientMsg::Instance(opts.instance).encode(&mut named);
        writer.send(&named)?;
    }
    log!("connected to {host_name}: remote screen {width}x{height}");
    Ok(Connection { host_name, monitors, monitor, addr, stream, pulse, reader, writer, width, height, flags })
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Bulk messages allowed to wait in an `OutQueue` before `send_bulk` blocks.
pub const BULK_DEPTH: usize = 8;
/// Control messages allowed to wait in an `OutQueue`. Only local input, settings and the
/// clipboard queue up there (acks keep just the newest, mouse moves merge), so this many
/// waiting means the host stopped reading: the queue gives up rather than grow without end.
pub const CONTROL_DEPTH: usize = 4096;
/// Bytes of text (clipboard, mostly) allowed to wait among those control messages: eight full
/// clipboards. Counting entries alone would let a host that stops reading hold `CONTROL_DEPTH`
/// clipboard texts of up to 1 MiB each, a host-set text echoed back by a local clipboard
/// manager being one way to make them. A new clipboard text replaces a waiting one (`send`),
/// so only texts with keys or clicks between them, each of which may paste one, add up.
pub const CONTROL_BYTES: usize = 8 << 20;
/// Why a session ends when its `OutQueue` gave up.
pub const STALLED: &str = "the host stopped reading what this viewer sends";

/// Outgoing messages of one session, in two priorities. Control traffic (input, acks,
/// pings, settings) always leaves before bulk traffic (file data), and bulk producers block
/// while `BULK_DEPTH` messages are waiting, so a file transfer never starves input. Nor does it
/// fill the link with file data that input would have to wait behind (`flow::Bulk`).
pub struct OutQueue {
    state: Mutex<OutState>,
    ready: Condvar,
    space: Condvar,
}

#[derive(Default)]
struct OutState {
    control: VecDeque<ClientMsg>,
    bulk: VecDeque<ClientMsg>,
    /// The newest frame acknowledgement not sent yet: the host keeps only the latest, and one
    /// per frame would let a host that floods frames and reads slowly fill the queue.
    ack: Option<u32>,
    /// The file data on its way to a host that says how far it got with it.
    flow: Option<Bulk>,
    /// Messages of file data from that host dealt with (wraps around), and whether it is still
    /// to be told.
    taken: u32,
    tell_taken: bool,
    /// `held_bytes` of the messages in `control`.
    control_bytes: usize,
    closed: bool,
    /// Closed because `CONTROL_DEPTH` control messages (or `CONTROL_BYTES`) were waiting.
    stalled: bool,
}

/// Bytes `m` holds beyond its fixed fields (text and data), as counted against `CONTROL_BYTES`.
fn held_bytes(m: &ClientMsg) -> usize {
    match m {
        ClientMsg::Clipboard(t) | ClientMsg::Text(t) | ClientMsg::FileBegin { name: t, .. } => t.len(),
        ClientMsg::FileData { data, .. } => data.len(),
        _ => 0,
    }
}

/// Where in `control` a new clipboard text goes in place of a waiting one: the latest one,
/// unless a key, typed text or a mouse button was queued after it. That may paste it on the
/// host, which must have it first.
fn waiting_text(control: &VecDeque<ClientMsg>) -> Option<usize> {
    for (i, m) in control.iter().enumerate().rev() {
        match m {
            ClientMsg::Clipboard(_) => return Some(i),
            ClientMsg::Key { .. } | ClientMsg::Text(_) | ClientMsg::MouseButton { .. } => return None,
            _ => {}
        }
    }
    None
}

/// What `OutQueue::next` produced.
#[derive(Debug, PartialEq)]
pub enum Next {
    Msg(ClientMsg),
    /// Nothing to send within the timeout.
    Idle,
    /// The queue was closed; the writer should stop.
    Closed,
}

impl Default for OutQueue {
    fn default() -> Self {
        OutQueue { state: Mutex::new(OutState::default()), ready: Condvar::new(), space: Condvar::new() }
    }
}

impl OutQueue {
    /// The queue of a session with a host that announced `flags` (`proto::F_*`).
    pub fn new(flags: u32) -> OutQueue {
        let out = OutQueue::default();
        if flags & F_FILE_FLOW != 0 {
            lock(&out.state).flow = Some(Bulk::new(Instant::now()));
        }
        out
    }

    /// Queues a control message; false once the queue is closed. A mouse move replaces a
    /// mouse move still waiting at the end of the queue, so a slow link does not replay a
    /// backlog of stale positions; wheel movement is added to that waiting there, and an ack
    /// replaces any waiting ack. A clipboard text replaces a waiting one in its place
    /// (`waiting_text`), so copying again and again over a slow link sends only the latest.
    /// Typed text joins text waiting at the end of the queue: a program types faster than a
    /// message per character leaves. With `CONTROL_DEPTH` messages or `CONTROL_BYTES` of text
    /// waiting the queue closes as `stalled`: the caller should end the session. (One message
    /// is always taken while nothing waits.)
    pub fn send(&self, m: ClientMsg) -> bool {
        let mut s = lock(&self.state);
        if s.closed {
            return false;
        }
        let replaces = if matches!(m, ClientMsg::Clipboard(_)) { waiting_text(&s.control) } else { None };
        match (s.control.back_mut(), &m) {
            (_, &ClientMsg::Ack(id)) => s.ack = Some(id),
            (Some(last @ ClientMsg::MouseMove { .. }), ClientMsg::MouseMove { .. }) => *last = m,
            (Some(ClientMsg::Text(last)), ClientMsg::Text(t)) if last.len() + t.len() <= MAX_TEXT => {
                last.push_str(t);
                s.control_bytes += t.len();
            }
            (Some(ClientMsg::Wheel { delta: waiting, horizontal: axis }), &ClientMsg::Wheel { delta, horizontal })
                if *axis == horizontal && waiting.checked_add(delta).is_some() =>
            {
                *waiting += delta
            }
            _ => {
                let freed = replaces.map_or(0, |i| held_bytes(&s.control[i]));
                let bytes = s.control_bytes - freed + held_bytes(&m);
                let full = replaces.is_none() && s.control.len() >= CONTROL_DEPTH;
                if full || (!s.control.is_empty() && bytes > CONTROL_BYTES) {
                    s.stalled = true;
                    drop(s);
                    self.close();
                    return false;
                }
                s.control_bytes = bytes;
                match replaces {
                    Some(i) => s.control[i] = m,
                    None => s.control.push_back(m),
                }
            }
        }
        self.ready.notify_one();
        true
    }

    /// The queue gave up because the peer stopped reading (see `send`).
    pub fn stalled(&self) -> bool {
        lock(&self.state).stalled
    }

    /// Queues a bulk message, waiting while the bulk queue is full; false once closed.
    pub fn send_bulk(&self, m: ClientMsg) -> bool {
        let mut s = lock(&self.state);
        while !s.closed && s.bulk.len() >= BULK_DEPTH {
            s = self.space.wait(s).unwrap_or_else(PoisonError::into_inner);
        }
        if s.closed {
            return false;
        }
        s.bulk.push_back(m);
        self.ready.notify_one();
        true
    }

    /// Queues `data` of the file `id`, waiting as `send_bulk` does.
    pub fn send_data(&self, id: u32, data: &[u8]) -> bool {
        let chunk = lock(&self.state).flow.as_ref().map_or(PLAIN_CHUNK, Bulk::chunk);
        data.chunks(chunk).all(|part| self.send_bulk(ClientMsg::FileData { id, data: part.to_vec() }))
    }

    /// The host is done with `count` messages of file data (`ServerMsg::FileTaken`).
    pub fn taken(&self, count: u32) {
        if let Some(f) = &mut lock(&self.state).flow {
            f.taken(count, Instant::now());
        }
        self.ready.notify_one();
    }

    /// Another `ServerMsg::FileData` was dealt with, whatever came of it.
    pub fn data_done(&self) {
        let mut s = lock(&self.state);
        if s.flow.is_some() {
            s.taken = s.taken.wrapping_add(1);
            s.tell_taken = true;
            self.ready.notify_one();
        }
    }

    /// The next message to send: the waiting ack, then control traffic, then bulk.
    pub fn next(&self, timeout: Duration) -> Next {
        let deadline = Instant::now() + timeout;
        let mut s = lock(&self.state);
        loop {
            if s.closed {
                return Next::Closed;
            }
            if let Some(id) = s.ack.take() {
                return Next::Msg(ClientMsg::Ack(id));
            }
            if std::mem::take(&mut s.tell_taken) {
                return Next::Msg(ClientMsg::FileTaken(s.taken));
            }
            if let Some(m) = s.control.pop_front() {
                s.control_bytes -= held_bytes(&m);
                return Next::Msg(m);
            }
            if s.flow.as_ref().is_none_or(Bulk::clear)
                && let Some(m) = s.bulk.pop_front()
            {
                if let (ClientMsg::FileData { data, .. }, Some(f)) = (&m, &mut s.flow) {
                    f.sent(data.len(), Instant::now());
                }
                self.space.notify_all();
                return Next::Msg(m);
            }
            let now = Instant::now();
            if now >= deadline {
                return Next::Idle;
            }
            s = self.ready.wait_timeout(s, deadline - now).unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    /// Waits `d` unless the queue is closed first; true if it is.
    fn closed_within(&self, d: Duration) -> bool {
        let r = self.space.wait_timeout_while(lock(&self.state), d, |s| !s.closed);
        r.unwrap_or_else(PoisonError::into_inner).0.closed
    }

    /// Drops everything queued and wakes all waiters; later sends fail.
    pub fn close(&self) {
        let mut s = lock(&self.state);
        s.closed = true;
        s.ack = None;
        s.control.clear();
        s.control_bytes = 0;
        s.bulk.clear();
        self.ready.notify_all();
        self.space.notify_all();
    }
}

/// Remote screen size changes a host may make back to back, and the pace after that. Each one
/// costs the viewer a new page-locked framebuffer (up to 256 MiB), a wipe of the old one and a
/// full repaint, for a few bytes from the host. A real host changes size only when its display
/// or the user's settings change; a faster one has its reader wait, so it only slows its own
/// session.
pub const RESIZE_BURST: u32 = 8;
pub const RESIZE_GAP: Duration = Duration::from_secs(1);

/// Paces remote screen size changes (see `RESIZE_BURST`).
pub struct ResizePacer {
    /// When the next change is due at the sustained pace.
    due: Instant,
}

impl ResizePacer {
    pub fn new(now: Instant) -> ResizePacer {
        ResizePacer { due: now }
    }

    /// A size change arrived at `now`: how long to wait before making it.
    pub fn wait(&mut self, now: Instant) -> Duration {
        let due = self.due.max(now);
        self.due = due + RESIZE_GAP;
        (due - now).saturating_sub(RESIZE_GAP * (RESIZE_BURST - 1))
    }
}

/// The framebuffer's lock, shared by the UI thread (painting) and a session's reader
/// (copying in what it decoded, `TileDecoder`). The reader takes it again right after each
/// band it copies, and a mutex is not fair, so under a stream of messages the UI thread (on
/// Windows also the keyboard hook it serves) could wait through band after band. The UI
/// thread announces its wait instead, and the reader lets it in before the next band.
pub struct FrameLock<T> {
    m: Mutex<T>,
    ui_waiting: AtomicBool,
}

/// How long a reader defers to the UI thread at most (it normally takes microseconds).
const UI_FIRST_FOR: Duration = Duration::from_millis(50);

impl<T> FrameLock<T> {
    pub fn new(v: T) -> FrameLock<T> {
        FrameLock { m: Mutex::new(v), ui_waiting: AtomicBool::new(false) }
    }

    /// Locks on the UI thread: waits for the band being copied, not for every one after it.
    pub fn ui(&self) -> LockResult<MutexGuard<'_, T>> {
        self.ui_waiting.store(true, Ordering::SeqCst);
        let g = self.m.lock();
        self.ui_waiting.store(false, Ordering::SeqCst);
        g
    }

    /// Locks on a reader, after the UI thread if that is waiting.
    pub fn reader(&self) -> LockResult<MutexGuard<'_, T>> {
        let until = Instant::now() + UI_FIRST_FOR;
        while self.ui_waiting.load(Ordering::SeqCst) && Instant::now() < until {
            std::thread::yield_now();
        }
        self.m.lock()
    }
}

/// Screen area a host may have decoded per second, in screens: twice the most a real host
/// sends (120 frames a second at most, each covering the screen at most twice). More only
/// keeps the viewer decoding, so it is treated as protocol abuse and ends the session.
pub const DECODE_SCREENS: u32 = 480;
/// How far a host may get ahead of that pace (frames held up on the link arrive together).
pub const DECODE_BURST: Duration = Duration::from_secs(1);
/// Bytes a reader copies into the framebuffer per turn at its lock (about a millisecond).
pub const COPY_BYTES: usize = 4 << 20;

/// Paces decoded screen area (see `DECODE_SCREENS`).
pub struct DecodeBudget {
    /// When everything decoded so far is paid off at the allowed pace.
    due: Instant,
}

impl DecodeBudget {
    pub fn new(now: Instant) -> DecodeBudget {
        DecodeBudget { due: now }
    }

    /// `pixels` of a `screen`-pixel screen were decoded at `now`: false once the host is more
    /// than `DECODE_BURST` ahead of the allowed pace.
    pub fn spend(&mut self, now: Instant, pixels: usize, screen: usize) -> bool {
        let per_second = DECODE_SCREENS as f64 * screen.max(1) as f64;
        self.due = self.due.max(now) + Duration::from_secs_f64(pixels as f64 / per_second);
        self.due - now <= DECODE_BURST
    }
}

/// How long a frame that comes in several messages may take before what there is of it is shown.
/// Quicker ones are shown whole: text that already scrolled over a page that did not yet looks
/// broken, however briefly.
const PART_AFTER: Duration = Duration::from_millis(100);
/// Rects decoded and not shown yet beyond which they are shown, however soon that is.
const MAX_DRAWN: usize = 1 << 16;
/// Parts that `Framebuffer::parts` tells apart at most.
const MAX_PARTS: usize = 16;

/// The remote screen as the window shows it.
pub struct Framebuffer {
    pub w: usize,
    pub h: usize,
    /// BGRA, top-down.
    pub px: LockedBuf,
    /// What changed since the window last looked, and whether the size did.
    pub dirty: Option<Rect>,
    pub resized: bool,
    /// What `dirty` spans, for a window that draws it part by part: a key that changes a line of
    /// text and the status bar far below leaves everything between them as it was.
    pub parts: Vec<Rect>,
    resizes: ResizePacer,
}

impl Framebuffer {
    pub fn new(w: usize, h: usize) -> Framebuffer {
        let resizes = ResizePacer::new(Instant::now());
        Framebuffer { w, h, px: LockedBuf::new(w * h * 4), dirty: None, resized: true, parts: Vec::new(), resizes }
    }

    /// Wipes the picture.
    pub fn clear(&mut self) {
        self.px = LockedBuf::new(0);
        (self.w, self.h, self.dirty) = (0, 0, None);
    }

    /// Notes that `parts` changed.
    fn note(&mut self, parts: &[Rect]) {
        if self.dirty.is_none() {
            self.parts.clear(); // The window has seen to those.
        }
        for &p in parts {
            self.dirty = Some(self.dirty.map_or(p, |d| d.union(p)));
            add_part(&mut self.parts, p);
        }
    }
}

/// Adds `r` to `parts`, as one with those it makes up a rectangle with. Once there are
/// `MAX_PARTS`, it is joined to the one with the least between them.
fn add_part(parts: &mut Vec<Rect>, mut r: Rect) {
    let area = |r: Rect| r.w * r.h;
    loop {
        // What belongs to neither, but to the rectangle around both.
        let between = |p: Rect| area(p.union(r)).saturating_sub(area(p) + area(r));
        let nearest = (0..parts.len()).min_by_key(|&i| between(parts[i]));
        let Some(i) = nearest.filter(|&i| parts.len() == MAX_PARTS || between(parts[i]) == 0) else { break };
        r = parts.swap_remove(i).union(r);
    }
    parts.push(r);
}

/// What came of a tiles message.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Update {
    pub frame: u32,
    /// The frame is complete, for the viewer to acknowledge.
    pub last: bool,
    /// The framebuffer shows something new.
    pub shown: bool,
}

/// A session reader's decoding. Each tiles message is decoded into the reader's own copy of
/// the screen without any lock held, and only the rects it drew are then copied into the
/// shared framebuffer, `COPY_BYTES` per turn at the lock. A host can make one message
/// take a second to decode (two screens of 64 Mpx), and the UI thread, which on Windows also
/// serves the keyboard hook of the whole desktop, must never wait that long for the lock.
pub struct TileDecoder {
    dec: Decoder,
    /// The reader's copy of the remote screen, `w`x`h` BGRA.
    back: LockedBuf,
    w: usize,
    h: usize,
    /// What is in it and not in the framebuffer yet.
    drawn: Vec<Rect>,
    /// When the frame that is coming in began to.
    since: Option<Instant>,
    budget: DecodeBudget,
}

impl TileDecoder {
    pub fn new() -> Result<TileDecoder> {
        let budget = DecodeBudget::new(Instant::now());
        Ok(TileDecoder { dec: Decoder::new()?, back: LockedBuf::new(0), w: 0, h: 0, drawn: Vec::new(), since: None, budget })
    }

    /// Decodes tiles message `p` and brings `fb` up to date with the frame it completes, or with
    /// what there is of one that takes long (`PART_AFTER`). A screen of another size replaces
    /// the framebuffer then, not before: until the new picture is there the old one stays.
    ///
    /// `live` is asked with the framebuffer locked, before it is changed: false once it belongs
    /// to a newer session, which a message for an older one must not draw on (`None`).
    /// `resized` is told of a new size, under that lock as well.
    pub fn apply(
        &mut self,
        p: &[u8],
        fb: &FrameLock<Framebuffer>,
        live: impl Fn() -> bool,
        resized: impl FnOnce(&Framebuffer),
    ) -> Result<Option<Update>> {
        let hdr = codec::parse_header(p)?;
        let (w, h) = (hdr.width, hdr.height);
        if (self.w, self.h) != (w, h) {
            check_screen_size(w, h)?;
            let wait = {
                let mut fb = fb.reader().unwrap_or_else(PoisonError::into_inner);
                if !live() {
                    return Ok(None);
                }
                fb.resizes.wait(Instant::now())
            };
            std::thread::sleep(wait);
            if self.w != 0 {
                log!("remote screen is now {w}x{h}");
            }
            // The old copy is wiped and freed before the new one is allocated.
            self.back = LockedBuf::new(0);
            self.back = LockedBuf::new(w * h * 4);
            (self.w, self.h) = (w, h);
            self.drawn.clear();
            self.since = None;
        }
        let since = *self.since.get_or_insert_with(Instant::now);
        self.dec.apply(p, self.back.as_mut_slice(), w, h)?;
        let rects = self.dec.rects();
        if !self.budget.spend(Instant::now(), rects.iter().map(|r| r.w * r.h).sum(), w * h) {
            bail!("the host sends far more screen updates than a real host can");
        }
        self.drawn.extend_from_slice(rects);
        if hdr.last {
            self.since = None;
        }
        let shown = hdr.last || since.elapsed() >= PART_AFTER || self.drawn.len() > MAX_DRAWN;
        if shown && !self.show(fb, live, resized)? {
            return Ok(None);
        }
        Ok(Some(Update { frame: hdr.frame, last: hdr.last, shown }))
    }

    /// Copies what was drawn into `fb`; false if it is not `live`.
    fn show(&mut self, fb: &FrameLock<Framebuffer>, live: impl Fn() -> bool, resized: impl FnOnce(&Framebuffer)) -> Result<bool> {
        let reader = || fb.reader().unwrap_or_else(PoisonError::into_inner);
        let mut parts = Vec::new();
        self.drawn.iter().for_each(|r| add_part(&mut parts, *r));
        let mut at = (0, 0);
        loop {
            let mut fb = reader();
            if !live() {
                return Ok(false);
            }
            if (fb.w, fb.h) != (self.w, self.h) {
                break;
            }
            if copy_rects(self.back.as_slice(), fb.px.as_mut_slice(), self.w, &self.drawn, &mut at, COPY_BYTES) {
                fb.note(&parts);
                self.drawn.clear();
                return Ok(true);
            }
        }
        // A new size: this copy becomes the framebuffer. Only then, with the old one wiped and
        // freed, is another allocated, page-locked and filled: a screen is up to 256 MiB, and
        // three of them are never held. Under the lock buffers are only swapped.
        let whole = [Rect { x: 0, y: 0, w: self.w, h: self.h }];
        self.drawn.clear();
        let old = {
            let mut fb = reader();
            if !live() {
                return Ok(false);
            }
            let old = std::mem::replace(&mut fb.px, std::mem::replace(&mut self.back, LockedBuf::new(0)));
            (fb.w, fb.h) = (self.w, self.h);
            fb.dirty = None;
            fb.note(&whole);
            fb.resized = true;
            resized(&fb);
            old
        };
        drop(old);
        self.back = LockedBuf::new(self.w * self.h * 4);
        at = (0, 0);
        loop {
            let fb = reader();
            if (fb.w, fb.h) != (self.w, self.h) {
                bail!("the picture was cleared");
            }
            if copy_rects(fb.px.as_slice(), self.back.as_mut_slice(), self.w, &whole, &mut at, COPY_BYTES) {
                return Ok(true);
            }
        }
    }
}

/// Copies the rows of `rects` from `src` to `dst` (both BGRA, `w` pixels wide) from `*at`
/// (rect index, row within it) on, stopping once `limit` bytes were copied (always at least
/// one row); true once the last row is done.
fn copy_rects(src: &[u8], dst: &mut [u8], w: usize, rects: &[Rect], at: &mut (usize, usize), limit: usize) -> bool {
    let mut copied = 0;
    while let Some(r) = rects.get(at.0) {
        while at.1 < r.h {
            if copied >= limit {
                return false;
            }
            let o = ((r.y + at.1) * w + r.x) * 4;
            dst[o..o + r.w * 4].copy_from_slice(&src[o..o + r.w * 4]);
            copied += r.w * 4;
            at.1 += 1;
        }
        *at = (at.0 + 1, 0);
    }
    true
}

/// How often the viewer pings the host.
pub const PING_EVERY: Duration = Duration::from_secs(2);
/// A host not heard for this long is one the user should know about: it answers each ping, and
/// says something itself every 5 seconds, which an answer waiting its turn on a slow link
/// leaves alone.
pub const QUIET_AFTER: Duration = Duration::from_secs(6);
/// Silence after which the connection is given up, for a new one: when a network goes away
/// (another Wi-Fi, a lift, a computer that was asleep), TCP alone would take minutes to notice.
/// A host that does not announce `F_FILE_FLOW` has `IO_TIMEOUT`: it says nothing while it waits
/// for its disk to have a file.
const DEAD_AFTER: Duration = Duration::from_secs(15);
/// How soon a host has to be heard after the viewer itself did not run for a while.
const AWAKE_FOR: Duration = Duration::from_secs(4);
/// Why a session ends when the host is not heard any more.
pub const SILENT: &str = "the host does not answer any more";

/// What a session's threads know of its link: whether the host is heard, and how far away it is.
pub struct Pulse {
    start: Instant,
    /// Since when the reader has been waiting for something to come from the host, in
    /// microseconds since `start` (`BUSY`: it is not, but works on what came).
    waiting: AtomicU64,
    /// The latest round trip in microseconds (`u64::MAX`: none yet).
    rtt: AtomicU64,
}

const BUSY: u64 = u64::MAX;

impl Default for Pulse {
    fn default() -> Self {
        Pulse { start: Instant::now(), waiting: AtomicU64::new(0), rtt: AtomicU64::new(u64::MAX) }
    }
}

impl Pulse {
    fn us(&self) -> u64 {
        self.start.elapsed().as_micros() as u64
    }

    /// A ping to send now.
    fn ping(&self) -> ClientMsg {
        ClientMsg::Ping(self.us())
    }

    /// The host answered the ping that carried `t`.
    pub fn pong(&self, t: u64) {
        if let Some(d) = self.us().checked_sub(t) {
            self.rtt.store(d, Ordering::Relaxed);
        }
    }

    /// The latest round trip in milliseconds, once there was one.
    pub fn rtt_ms(&self) -> Option<u64> {
        Some(self.rtt.load(Ordering::Relaxed)).filter(|r| *r != u64::MAX).map(|r| r / 1000)
    }

    /// How long the viewer has listened and not heard the host.
    pub fn silence(&self) -> Duration {
        Duration::from_micros(self.us().saturating_sub(self.waiting.load(Ordering::Relaxed)))
    }

    /// Seconds of silence to tell the user about, if any.
    pub fn quiet(&self) -> Option<u64> {
        Some(self.silence()).filter(|d| *d >= QUIET_AFTER).map(|d| d.as_secs())
    }
}

/// A session's incoming stream. Every byte is a sign of life: a slow link can take longer than
/// `DEAD_AFTER` for a single message. And while nobody reads, nobody can tell that the host is
/// silent.
pub struct Heard {
    s: TcpStream,
    pulse: Arc<Pulse>,
}

impl Read for Heard {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.pulse.waiting.store(self.pulse.us(), Ordering::Relaxed);
        let r = self.s.read(buf);
        self.pulse.waiting.store(BUSY, Ordering::Relaxed);
        r
    }
}

/// When a silent link is given up (`watch`).
struct Patience {
    /// The silence that is too long.
    end: Duration,
    /// The latest look, by a clock that also runs while the computer sleeps.
    looked: SystemTime,
    /// The viewer was found not to have run for a while, and has since this long ago.
    awake: Option<Instant>,
}

impl Patience {
    /// Whether the link is to be given up at `now` (`wall` on the clock), after `silence`.
    fn over(&mut self, now: Instant, wall: SystemTime, silence: Duration) -> bool {
        let ran = wall.duration_since(self.looked).is_ok_and(|d| d < PING_EVERY + AWAKE_FOR);
        self.looked = wall;
        if !ran {
            self.awake = Some(now);
        }
        match self.awake.map(|t| now.saturating_duration_since(t)) {
            // Asleep (or stopped) it heard nothing: that says nothing of the host. What waited
            // for it here, or an answer to a new ping, has to come soon, though.
            Some(awake) if awake <= silence => awake >= AWAKE_FOR,
            Some(_) => {
                self.awake = None;
                false
            }
            None => silence >= self.end,
        }
    }
}

/// Watches the link of a session with a host that announced `flags` (`proto::F_*`) on a thread
/// of its own, sending the pings: returns true once the host has not been heard for too long,
/// and false once `out` is closed (the session ended). `quiet` is called whenever what to tell
/// the user of the silence changes (`Pulse::quiet`).
pub fn watch(out: &OutQueue, pulse: &Pulse, flags: u32, mut quiet: impl FnMut(Option<u64>)) -> bool {
    let end = if flags & F_FILE_FLOW != 0 { DEAD_AFTER } else { IO_TIMEOUT };
    let mut patience = Patience { end, looked: SystemTime::now(), awake: None };
    let (mut pinged, mut told) = (None::<Instant>, None);
    loop {
        if pinged.is_none_or(|t| t.elapsed() >= PING_EVERY) {
            pinged = Some(Instant::now());
            out.send(pulse.ping());
        }
        if out.closed_within(Duration::from_millis(500)) {
            return false;
        }
        if patience.over(Instant::now(), SystemTime::now(), pulse.silence()) {
            return true;
        }
        let q = pulse.quiet();
        if q != told {
            told = q;
            quiet(q);
        }
    }
}

/// How a session ended, as far as reconnecting is concerned.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EndKind {
    /// The host closed (or reset) the connection.
    Closed,
    /// The link failed: a timeout or a socket error.
    Network,
    /// Tampering, a protocol violation or a decoding failure: a new connection would not help.
    Fatal,
}

/// Classifies an error from sending or receiving records.
pub fn classify_link_error(e: &Error) -> EndKind {
    let s = e.to_string();
    if s == channel::CLOSED {
        EndKind::Closed
    } else if ["invalid record length", "record counter exhausted", "record authentication failed", "AES-GCM decryption failed"]
        .iter()
        .any(|p| s.starts_with(p))
    {
        EndKind::Fatal
    } else {
        EndKind::Network
    }
}

/// Start of the error for a key held by a key store that cannot be used now (the Android app's
/// Keystore key, once the unlock it needs has expired): only the user can fix that.
pub const KEY_UNAVAILABLE: &str = "key unavailable: ";

/// Whether a failed connection attempt is worth repeating. A wrong key, a protocol version
/// mismatch or a peer that is not safe-rdp will not fix itself, nor will a key that cannot be
/// used without the user, and a host that turned an automatic reconnect away has another viewer
/// to serve.
pub fn retryable(e: &Error) -> bool {
    let s = e.to_string();
    !["host failed authentication", "protocol version mismatch", "peer is not a safe-rdp endpoint", REFUSED, KEY_UNAVAILABLE]
        .iter()
        .any(|p| s.starts_with(p))
}

/// What kept a connection from being made, as far as its error tells: what a viewer can give
/// advice about, in its own words and language.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// Nothing answered: the PC is off, asleep or not on the network.
    NoAnswer,
    /// The PC answered that nothing listens there: safe-rdp does not share it now.
    NotSharing,
    /// No PC of that name.
    NotFound,
    /// The keys differ, or something is impersonating the host.
    WrongKey,
    /// Versions of safe-rdp that do not understand each other.
    Version,
    /// Something other than safe-rdp answered.
    NotSafeRdp,
    /// Closed without a word, as a host does that takes no connections from this address, or none
    /// for now.
    TurnedAway,
    /// The host has no monitor that is on.
    NoScreen,
    Other,
}

/// The `Failure` behind error `e` of `connect`. What the system said is told by its number, as
/// its words come in the user's language.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn failure(e: &str) -> Failure {
    let system = |e: &str| e.rsplit_once("(os error ")?.1.strip_suffix(')')?.parse::<u32>().ok();
    if e.starts_with("cannot resolve ") || e.ends_with(" has no addresses") {
        Failure::NotFound
    } else if e.starts_with("host failed authentication") {
        Failure::WrongKey
    } else if e.starts_with("protocol version mismatch") {
        Failure::Version
    } else if e.starts_with("peer is not a safe-rdp endpoint") {
        Failure::NotSafeRdp
    } else if e == channel::CLOSED {
        Failure::TurnedAway
    } else if e.strip_prefix(REFUSED) == Some(NO_SCREEN) {
        Failure::NoScreen
    } else if e.ends_with("connection timed out") {
        Failure::NoAnswer
    } else if e.starts_with("cannot connect to ") {
        // Refused; timed out, network or host unreachable, host down: on Windows, Linux, macOS.
        match system(e) {
            Some(10061 | 111 | 61) => Failure::NotSharing,
            Some(10060 | 10051 | 10065 | 10064 | 110 | 101 | 113 | 112 | 60 | 51 | 65 | 64) => Failure::NoAnswer,
            _ => Failure::Other,
        }
    } else {
        Failure::Other
    }
}

/// A host notice this shortly before an orderly close means the host announced the end.
pub const NOTICE_GRACE: Duration = Duration::from_secs(3);
/// An auto-reconnected session closed by the host within this time was most likely taken
/// over by another viewer: stop instead of fighting over the host.
pub const QUICK_CLOSE: Duration = Duration::from_secs(10);
/// Reconnect attempts stop after this long.
pub const RECONNECT_FOR: Duration = Duration::from_secs(300);

/// Whether to reconnect automatically after a session ended.
///
/// `lifetime` is how long the session ran, `was_reconnect` whether it was itself
/// established by an automatic reconnect, `since_notice` the time since the host's last notice.
pub fn should_reconnect(kind: EndKind, lifetime: Duration, was_reconnect: bool, since_notice: Option<Duration>) -> bool {
    match kind {
        EndKind::Fatal => false,
        EndKind::Network => true,
        EndKind::Closed => since_notice.is_none_or(|d| d >= NOTICE_GRACE) && !(was_reconnect && lifetime < QUICK_CLOSE),
    }
}

/// Delay before reconnect attempt `attempt` (0-based): 1, 2, then 4 s, so that the picture is
/// back soon after the network is. (Trying costs next to nothing.)
pub fn reconnect_delay(attempt: u32) -> Duration {
    Duration::from_secs(1 << attempt.min(2))
}

/// Frames per second and Mbit/s over windows of at least one second.
pub struct RateMeter {
    at: Instant,
    frames: u64,
    bytes: u64,
}

impl RateMeter {
    pub fn new(now: Instant) -> RateMeter {
        RateMeter { at: now, frames: 0, bytes: 0 }
    }

    /// Feeds running totals; returns `(fps, mbit_per_s)` once a second has passed.
    pub fn update(&mut self, now: Instant, frames: u64, bytes: u64) -> Option<(f64, f64)> {
        let dt = now.saturating_duration_since(self.at).as_secs_f64();
        if dt < 1.0 {
            return None;
        }
        let fps = frames.saturating_sub(self.frames) as f64 / dt;
        let mbps = bytes.saturating_sub(self.bytes) as f64 * 8.0 / dt / 1e6;
        *self = RateMeter { at: now, frames, bytes };
        Some((fps, mbps))
    }
}

/// "12 ms · 30 fps · 4.2 Mbit/s" (round trip unknown: "– ms").
pub fn stats_text(rtt_ms: Option<u64>, fps: f64, mbps: f64) -> String {
    let rtt = rtt_ms.map_or_else(|| "–".to_string(), |r| r.min(99_999).to_string());
    let rate = if mbps < 10.0 { format!("{mbps:.1}") } else { format!("{:.0}", mbps.min(99_999.0)) };
    format!("{rtt} ms · {:.0} fps · {rate} Mbit/s", fps.clamp(0.0, 999.0))
}

/// "45 %" style progress of `done` out of `total` bytes (an empty file is complete).
pub fn percent(done: u64, total: u64) -> u32 {
    if total == 0 { 100 } else { (done.min(total) as u128 * 100 / total as u128) as u32 }
}

/// Files from the host are accepted only after asking for them: the first must start within
/// this time of the request, each next one within this time of progress on the files accepted
/// so far. So a host cannot push files nobody asked for.
pub const PULL_WINDOW_MS: u64 = 30_000;
/// Most files one request accepts (the host sends at most this many).
pub const PULL_MAX_FILES: u32 = 1000;

/// What the host sends of its files, on its way to the thread that saves them.
pub enum Arrived {
    Begin { id: u32, size: u64, name: String },
    Data { id: u32, data: Vec<u8> },
    End { id: u32, sha256: [u8; 32] },
}

impl Backlog<Arrived> {
    /// Leaves `m`, a message about a file, to the thread that saves them.
    pub fn leave(&self, m: ServerMsg) -> Result<()> {
        let left = match m {
            ServerMsg::FileBegin { id, size, name } => self.put(Arrived::Begin { id, size, name }, 0),
            ServerMsg::FileData { id, data } => self.put(Arrived::Data { id, data: data.to_vec() }, data.len()),
            ServerMsg::FileEnd { id, sha256 } => self.put(Arrived::End { id, sha256 }, 0),
            _ => true,
        };
        if left { Ok(()) } else { Err("files cannot be saved any more".into()) }
    }
}

/// Runs a session's reader, `read`, which leaves files that arrive to `save`, on a thread of its
/// own: nothing else waits for a disk that takes its time, neither the picture nor the host's
/// signs of life (`Pulse`). Returns when both are done: `save` has all that came by then, and
/// whatever arrived whole is there before the session's end is told.
pub fn saving<R>(save: impl FnOnce(&Backlog<Arrived>) + Send, read: impl FnOnce(&Backlog<Arrived>) -> R) -> std::io::Result<R> {
    let files = Backlog::default();
    std::thread::scope(|s| {
        let end = Closes(&files);
        std::thread::Builder::new().name("save".into()).spawn_scoped(s, || {
            let _end = Closes(&files);
            save(&files);
        })?;
        let r = read(&files);
        drop(end);
        Ok(r)
    })
}

/// Which files from the host the user asked for. A request ("Get copied files") lets the first
/// file start within `PULL_WINDOW_MS`; after that only progress on files already accepted keeps
/// the window open (a new file alone never does), for at most `PULL_MAX_FILES` files per
/// request. The host sends one batch at a time, so a second request during a long batch must
/// not cut the first one off.
#[derive(Default)]
pub struct Pull {
    /// Number of the latest request (0: never asked).
    request: u32,
    /// New files are accepted while `now < until`; 0 means nothing was requested.
    until: u64,
    files_left: u32,
    /// The request for which the user was last told that files came too late.
    warned: u32,
}

impl Pull {
    /// The user asked for the host's copied files at session time `now` (ms).
    pub fn request(&mut self, now: u64) {
        self.request = self.request.wrapping_add(1).max(1);
        self.until = self.until.max(now + PULL_WINDOW_MS);
        self.files_left = PULL_MAX_FILES;
    }

    /// The host starts a file: the request it is accepted for, or `None` if nobody asked.
    pub fn begin(&mut self, now: u64) -> Option<u32> {
        if self.until == 0 || now >= self.until || self.files_left == 0 {
            return None;
        }
        self.files_left -= 1;
        Some(self.request)
    }

    /// Data or the end of an accepted file arrived: the next file may follow.
    pub fn progress(&mut self, now: u64) {
        if self.until != 0 {
            self.until = self.until.max(now + PULL_WINDOW_MS);
        }
    }

    /// A file was refused: whether to tell the user (once per request, and only when they did
    /// ask at some point, i.e. it came too late rather than unasked).
    pub fn tell_refused(&mut self) -> bool {
        if self.request == 0 || self.warned == self.request {
            return false;
        }
        self.warned = self.request;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::Secret;

    #[test]
    fn files_arrive_only_when_asked() {
        let mut p = Pull::default();
        // Nothing requested: refused even in the session's first millisecond, and no message
        // (nobody asked, so nothing was missed).
        assert_eq!(p.begin(0), None);
        assert_eq!(p.begin(5), None);
        p.progress(5);
        assert_eq!(p.begin(6), None);
        assert!(!p.tell_refused());
        p.request(1000);
        p.begin(1000 + PULL_WINDOW_MS - 1).expect("first file within the window");
        // A new file alone never keeps the window open...
        assert_eq!(p.begin(1000 + PULL_WINDOW_MS), None);
        // ...progress on an accepted file does.
        p.progress(40_000);
        assert!(p.begin(40_000 + PULL_WINDOW_MS - 1).is_some());
        assert_eq!(p.begin(40_000 + PULL_WINDOW_MS), None);
        // Too late after a request: told once per request.
        assert!(p.tell_refused() && !p.tell_refused());
        p.request(100_000);
        assert!(p.tell_refused());
    }

    #[test]
    fn a_second_request_does_not_cut_off_the_first_batch() {
        // The host sends one batch at a time and answers a second request with a notice only.
        let mut p = Pull::default();
        p.request(0);
        assert!(p.begin(10).is_some()); // a large file A
        p.request(20_000); // asked again while A is still arriving
        for t in (20_000..200_000).step_by(10_000) {
            p.progress(t); // A's data keeps coming
        }
        assert!(p.begin(200_001).is_some(), "B, the next file of the first batch, was refused");
        // Long pulls keep going as long as data flows, with no overall time limit.
        for t in (200_000..10_000_000).step_by(20_000) {
            p.progress(t);
        }
        assert!(p.begin(10_000_001).is_some());
    }

    #[test]
    fn one_request_accepts_a_bounded_pull() {
        let mut p = Pull::default();
        p.request(0);
        for i in 0..PULL_MAX_FILES as u64 {
            assert!(p.begin(i).is_some(), "file {i}");
            p.progress(i);
        }
        assert_eq!(p.begin(PULL_MAX_FILES as u64), None);
        // A new request starts a new budget.
        p.request(2000);
        assert!(p.begin(2001).is_some());
        // Without progress the window closes again.
        assert_eq!(p.begin(2000 + PULL_WINDOW_MS + 5_000), None);
    }
    use std::sync::Arc;

    #[test]
    fn control_overtakes_bulk_and_bulk_is_bounded() {
        let q = Arc::new(OutQueue::default());
        for i in 0..BULK_DEPTH as u32 {
            assert!(q.send_bulk(ClientMsg::FileData { id: i, data: vec![1] }));
        }
        // A further bulk message must wait until the writer takes one.
        let producer = {
            let q = q.clone();
            std::thread::spawn(move || q.send_bulk(ClientMsg::FileEnd { id: 99, sha256: [0; 32] }))
        };
        std::thread::sleep(Duration::from_millis(50));
        assert!(!producer.is_finished());
        assert!(q.send(ClientMsg::Ack(7)));
        assert_eq!(q.next(Duration::ZERO), Next::Msg(ClientMsg::Ack(7)));
        assert_eq!(q.next(Duration::ZERO), Next::Msg(ClientMsg::FileData { id: 0, data: vec![1] }));
        assert!(producer.join().unwrap());
        let mut ids = vec![];
        while let Next::Msg(m) = q.next(Duration::from_millis(10)) {
            ids.push(match m {
                ClientMsg::FileData { id, .. } | ClientMsg::FileEnd { id, .. } => id,
                other => panic!("unexpected {other:?}"),
            });
        }
        assert_eq!(ids, [1, 2, 3, 4, 5, 6, 7, 99]);
        assert_eq!(q.next(Duration::from_millis(5)), Next::Idle);
    }

    #[test]
    fn file_data_waits_until_the_host_takes_what_is_on_its_way() {
        let q = OutQueue::new(F_FILES | F_FILE_FLOW);
        assert!(q.send_data(3, &[7; 100_000]) && q.send_bulk(ClientMsg::FileEnd { id: 3, sha256: [0; 32] }));
        let len = |n: Next| match n {
            Next::Msg(ClientMsg::FileData { id: 3, data }) => data.len(),
            other => panic!("unexpected {other:?}"),
        };
        let first = len(q.next(Duration::ZERO)) + len(q.next(Duration::ZERO));
        assert!(first < 50_000);
        // Two are on their way: the rest waits, but nothing else does.
        assert_eq!(q.next(Duration::ZERO), Next::Idle);
        q.send(ClientMsg::Refresh);
        assert_eq!(q.next(Duration::ZERO), Next::Msg(ClientMsg::Refresh));
        let (mut sent, mut count) = (first, 2);
        while sent < 100_000 {
            q.taken(count);
            sent += len(q.next(Duration::ZERO));
            count += 1;
        }
        assert_eq!(sent, 100_000);
        q.taken(count);
        assert_eq!(q.next(Duration::ZERO), Next::Msg(ClientMsg::FileEnd { id: 3, sha256: [0; 32] }));
        // What the host sends is counted for it, told once each time.
        q.data_done();
        q.data_done();
        assert_eq!(q.next(Duration::ZERO), Next::Msg(ClientMsg::FileTaken(2)));
        assert_eq!(q.next(Duration::ZERO), Next::Idle);
        // An older host says nothing, and is told nothing.
        let q = OutQueue::new(F_FILES);
        assert!(q.send_data(3, &[7; 400_000]));
        q.data_done();
        let sent: usize = (0..7).map(|_| len(q.next(Duration::ZERO))).sum();
        assert_eq!((sent, q.next(Duration::ZERO)), (400_000, Next::Idle));
    }

    #[test]
    fn close_wakes_blocked_producers_and_coalesces_moves() {
        let q = Arc::new(OutQueue::default());
        q.send(ClientMsg::MouseMove { x: 1, y: 1 });
        q.send(ClientMsg::MouseMove { x: 2, y: 2 });
        q.send(ClientMsg::MouseButton { button: BTN_LEFT, down: true });
        q.send(ClientMsg::MouseMove { x: 3, y: 3 });
        assert_eq!(q.next(Duration::ZERO), Next::Msg(ClientMsg::MouseMove { x: 2, y: 2 }));
        assert_eq!(q.next(Duration::ZERO), Next::Msg(ClientMsg::MouseButton { button: BTN_LEFT, down: true }));
        assert_eq!(q.next(Duration::ZERO), Next::Msg(ClientMsg::MouseMove { x: 3, y: 3 }));
        for _ in 0..BULK_DEPTH {
            q.send_bulk(ClientMsg::FilePull);
        }
        let blocked = {
            let q = q.clone();
            std::thread::spawn(move || q.send_bulk(ClientMsg::FilePull))
        };
        std::thread::sleep(Duration::from_millis(30));
        q.close();
        assert!(!blocked.join().unwrap());
        assert!(!q.send(ClientMsg::Refresh));
        assert_eq!(q.next(Duration::from_secs(5)), Next::Closed);
    }

    #[test]
    fn waiting_wheel_movement_adds_up() {
        let q = OutQueue::default();
        let wheel = |delta, horizontal| ClientMsg::Wheel { delta, horizontal };
        for m in [wheel(120, false), wheel(-30, false), wheel(7, true), wheel(8, true), wheel(5, false)] {
            q.send(m);
        }
        // What was scrolled at another place, or would not fit in one message, stays apart.
        q.send(ClientMsg::MouseMove { x: 1, y: 1 });
        for m in [wheel(5, false), wheel(i16::MAX - 5, false), wheel(1, false)] {
            q.send(m);
        }
        let mut sent = Vec::new();
        while let Next::Msg(m) = q.next(Duration::ZERO) {
            sent.push(m);
        }
        let moved = ClientMsg::MouseMove { x: 1, y: 1 };
        assert_eq!(sent, [wheel(90, false), wheel(15, true), wheel(5, false), moved, wheel(i16::MAX, false), wheel(1, false)]);
    }

    #[test]
    fn acks_keep_only_the_newest_and_go_first() {
        let q = OutQueue::default();
        q.send(ClientMsg::MouseButton { button: BTN_LEFT, down: true });
        // A host flooding tiny frames while reading slowly: one ack waits, not a million.
        for id in 1..=1_000_000 {
            assert!(q.send(ClientMsg::Ack(id)));
        }
        q.send(ClientMsg::Refresh);
        assert_eq!(q.next(Duration::ZERO), Next::Msg(ClientMsg::Ack(1_000_000)));
        assert_eq!(q.next(Duration::ZERO), Next::Msg(ClientMsg::MouseButton { button: BTN_LEFT, down: true }));
        assert_eq!(q.next(Duration::ZERO), Next::Msg(ClientMsg::Refresh));
        assert_eq!(q.next(Duration::ZERO), Next::Idle);
        q.send(ClientMsg::Ack(7));
        q.close();
        assert_eq!(q.next(Duration::ZERO), Next::Closed);
    }

    #[test]
    fn a_host_that_stops_reading_stalls_the_queue() {
        let q = Arc::new(OutQueue::default());
        let key = |i: usize| ClientMsg::Key { vk: i as u16, scan: 0, flags: 0 };
        for i in 0..CONTROL_DEPTH - 1 {
            assert!(q.send(key(i)));
        }
        assert!(q.send(ClientMsg::MouseMove { x: 1, y: 1 }));
        // Full, but merged messages still fit.
        assert!(q.send(ClientMsg::MouseMove { x: 2, y: 2 }) && q.send(ClientMsg::Ack(3)));
        assert!(!q.stalled());
        let producer = {
            let q = q.clone();
            std::thread::spawn(move || {
                for _ in 0..=BULK_DEPTH {
                    if !q.send_bulk(ClientMsg::FilePull) {
                        return false;
                    }
                }
                true
            })
        };
        assert!(!q.send(key(0)));
        assert!(q.stalled());
        // Closed: memory released, the writer and blocked producers stop, later sends fail.
        assert!(!producer.join().unwrap());
        assert_eq!(q.next(Duration::ZERO), Next::Closed);
        assert!(!q.send(ClientMsg::Ack(4)) && !q.send(ClientMsg::MouseMove { x: 3, y: 3 }));
        // An ordinary close is not a stall.
        let q = OutQueue::default();
        q.close();
        assert!(!q.send(key(0)) && !q.stalled());
    }

    #[test]
    fn typed_text_that_waits_travels_together() {
        let q = OutQueue::default();
        let text = |s: &str| ClientMsg::Text(s.into());
        let enter = || ClientMsg::Key { vk: 13, scan: 0x1c, flags: 0 };
        for m in [text("h"), text("가"), text("😀"), enter(), text("x")] {
            assert!(q.send(m));
        }
        let next = || q.next(Duration::ZERO);
        assert_eq!([next(), next(), next()], [Next::Msg(text("h가😀")), Next::Msg(enter()), Next::Msg(text("x"))]);
        // No message grows beyond what a host takes in one.
        for _ in 0..MAX_TEXT / 3 + 1 {
            assert!(q.send(text("가")));
        }
        assert_eq!(lock(&q.state).control_bytes, MAX_TEXT / 3 * 3 + 3);
        assert_eq!([next(), next()], [Next::Msg(text(&"가".repeat(MAX_TEXT / 3))), Next::Msg(text("가"))]);
        assert_eq!(next(), Next::Idle);
        assert_eq!(lock(&q.state).control_bytes, 0);
    }

    #[test]
    fn queued_text_is_bounded_in_bytes() {
        let q = OutQueue::default();
        let text = || ClientMsg::Clipboard("x".repeat(MAX_CLIPBOARD));
        // Ctrl+V after each text: each one may be pasted, so none replaces another.
        let paste = || ClientMsg::Key { vk: b'V' as u16, scan: 0x2f, flags: 0 };
        let full = CONTROL_BYTES / MAX_CLIPBOARD;
        for _ in 0..full {
            assert!(q.send(text()) && q.send(paste()));
        }
        // Small messages still fit; the writer taking a text makes room for another.
        assert!(q.send(ClientMsg::Refresh));
        assert!(matches!(q.next(Duration::ZERO), Next::Msg(ClientMsg::Clipboard(_))));
        assert!(q.send(text()) && q.send(paste()));
        assert!(!q.stalled());
        // Far fewer than `CONTROL_DEPTH` entries, but the bytes are what a host must not pile up.
        assert!(!q.send(text()));
        assert!(q.stalled());
        assert_eq!(q.next(Duration::ZERO), Next::Closed);
        // One message is always taken while nothing waits, however large.
        let q = OutQueue::default();
        assert!(q.send(ClientMsg::FileData { id: 1, data: vec![0; CONTROL_BYTES + 1] }));
        assert!(matches!(q.next(Duration::ZERO), Next::Msg(ClientMsg::FileData { .. })));
        assert!(q.send(text()) && q.send(ClientMsg::Key { vk: 1, scan: 0, flags: 0 }) && !q.stalled());
    }

    #[test]
    fn copying_again_sends_only_the_latest_text() {
        let q = OutQueue::default();
        let text = |c: char| ClientMsg::Clipboard(c.to_string().repeat(MAX_CLIPBOARD));
        q.send(ClientMsg::Key { vk: b'A' as u16, scan: 0x1e, flags: 0 });
        // A slow link: copied a hundred times while pings and mouse moves queue up between
        // the copies, far more than `CONTROL_BYTES`. One text waits, the latest, in the place of
        // the first.
        for i in 0..100u32 {
            assert!(q.send(text(char::from(b'a' + (i % 26) as u8))), "copy {i}");
            assert!(q.send(ClientMsg::Ping(i as u64)) && q.send(ClientMsg::MouseMove { x: i as u16, y: 0 }));
        }
        assert!(!q.stalled());
        assert_eq!(lock(&q.state).control_bytes, MAX_CLIPBOARD);
        assert!(matches!(q.next(Duration::ZERO), Next::Msg(ClientMsg::Key { .. })));
        assert!(matches!(q.next(Duration::ZERO), Next::Msg(ClientMsg::Clipboard(t)) if t == "v".repeat(MAX_CLIPBOARD)));
        assert_eq!(q.next(Duration::ZERO), Next::Msg(ClientMsg::Ping(0)));
        // A key or a click after a text may paste it on the host, which must have it first:
        // the next text waits behind them, and one after that replaces that next one.
        let small = |t: &str| ClientMsg::Clipboard(t.into());
        let pastes: [fn() -> ClientMsg; 2] =
            [|| ClientMsg::Key { vk: b'V' as u16, scan: 0x2f, flags: 0 }, || ClientMsg::MouseButton { button: BTN_RIGHT, down: true }];
        for paste in pastes {
            let q = OutQueue::default();
            for m in [small("a"), paste(), ClientMsg::Ping(1), small("b"), small("c")] {
                assert!(q.send(m));
            }
            for want in [small("a"), paste(), ClientMsg::Ping(1), small("c")] {
                assert_eq!(q.next(Duration::ZERO), Next::Msg(want));
            }
            assert_eq!(q.next(Duration::ZERO), Next::Idle);
            assert_eq!(lock(&q.state).control_bytes, 0);
        }
    }

    #[test]
    fn decoding_is_paced_by_screen_area() {
        let t0 = Instant::now();
        let screen = 1000;
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        // A host at the limit keeps going for a minute.
        let mut b = DecodeBudget::new(t0);
        let per_ms = DECODE_SCREENS as usize * screen / 1000;
        for ms in 0..60_000 {
            assert!(b.spend(at(ms), per_ms, screen), "at {ms} ms");
        }
        // Twice as fast is cut off once its lead passes `DECODE_BURST`.
        let mut b = DecodeBudget::new(t0);
        let cut = (0..10_000).find(|&ms| !b.spend(at(ms), 2 * per_ms, screen)).expect("never cut off");
        assert!((900..=1100).contains(&cut), "cut off after {cut} ms");
        // A burst of a whole second's worth is fine, and a quiet host earns it back.
        let mut b = DecodeBudget::new(t0);
        assert!(b.spend(t0, DECODE_SCREENS as usize * screen, screen));
        assert!(!b.spend(t0, screen, screen));
        let mut b = DecodeBudget::new(t0);
        assert!(b.spend(t0, DECODE_SCREENS as usize * screen, screen));
        assert!(b.spend(at(1000), DECODE_SCREENS as usize * screen, screen));
    }

    fn solid(x: usize, y: usize, w: usize, h: usize, v: u8) -> crate::codec::EncodedRect {
        crate::codec::EncodedRect { rect: Rect { x, y, w, h }, enc: crate::codec::ENC_SOLID, data: vec![v, v, v] }
    }

    #[test]
    fn rects_are_copied_in_bands() {
        let (w, h) = (64, 48);
        let rects = [Rect { x: 0, y: 0, w: 8, h: 4 }, Rect { x: 30, y: 20, w: 20, h: 25 }];
        let (src, mut dst) = (vec![9u8; w * h * 4], vec![7u8; w * h * 4]);
        // Rows are copied up to the limit at a time (at least one), and only those of the rects.
        let (mut at, mut calls) = ((0, 0), 0);
        while !copy_rects(&src, &mut dst, w, &rects, &mut at, 20 * 4 * 3) {
            calls += 1;
            assert!(calls < 100);
        }
        // Three wide rows' worth per call: the 4 short rows and 2 wide ones, then 3 wide rows
        // per call; the 9th call copies the last 2 and is done.
        assert_eq!(calls, 8);
        for (i, px) in dst.as_chunks::<4>().0.iter().enumerate() {
            let (x, y) = (i % w, i / w);
            let inside = (x < 8 && y < 4) || ((30..50).contains(&x) && (20..45).contains(&y));
            assert_eq!(*px, [if inside { 9 } else { 7 }; 4], "pixel {x},{y}");
        }
    }

    /// `frame` of `rects` for a `w`x`h` screen, cut into messages of one rect each.
    fn messages(frame: u32, w: usize, h: usize, rects: &[codec::EncodedRect]) -> Vec<Vec<u8>> {
        let mut msgs: Vec<Vec<u8>> = rects.iter().map(|r| {
            let r = codec::EncodedRect { rect: r.rect, enc: r.enc, data: r.data.clone() };
            codec::pack(frame, w, h, &[r]).remove(0)[1..].to_vec()
        }).collect();
        let last = msgs.len() - 1;
        msgs[..last].iter_mut().for_each(|m| m[4] = 0);
        msgs
    }

    #[test]
    fn frames_are_shown_whole_unless_they_take_long() {
        let (w, h) = (64, 48);
        let fb = FrameLock::new(Framebuffer::new(w, h));
        fb.ui().unwrap().resized = false;
        let mut td = TileDecoder::new().unwrap();
        let mut apply = |m: &[u8]| td.apply(m, &fb, || true, |_| panic!("resized")).unwrap().unwrap();
        let msgs = messages(7, w, h, &[solid(0, 0, 8, 4, 10), solid(30, 20, 20, 25, 20), solid(60, 40, 4, 8, 30)]);
        for m in &msgs[..2] {
            assert_eq!(apply(m), Update { frame: 7, last: false, shown: false });
            let fb = fb.ui().unwrap();
            assert!(fb.dirty.is_none() && fb.px.as_slice().iter().all(|b| *b == 0));
        }
        assert_eq!(apply(&msgs[2]), Update { frame: 7, last: true, shown: true });
        {
            let mut fb = fb.ui().unwrap();
            assert_eq!(fb.dirty.take(), Some(Rect { x: 0, y: 0, w: 64, h: 48 }));
            for (i, px) in fb.px.as_slice().as_chunks::<4>().0.iter().enumerate() {
                let (x, y) = (i % w, i / w);
                let want = match (x, y) {
                    (0..8, 0..4) => [10, 10, 10, 255],
                    (30..50, 20..45) => [20, 20, 20, 255],
                    (60.., 40..) => [30, 30, 30, 255],
                    _ => [0; 4],
                };
                assert_eq!(*px, want, "pixel {x},{y}");
            }
        }
        // The next one is slow in coming: from then on each part is shown as it comes, and the
        // part before with it. What the window has not looked at yet stays marked.
        let msgs = messages(8, w, h, &[solid(0, 0, 8, 4, 1), solid(8, 0, 8, 4, 2), solid(16, 0, 8, 4, 3), solid(24, 0, 8, 4, 4)]);
        assert!(!apply(&msgs[0]).shown);
        std::thread::sleep(PART_AFTER);
        assert_eq!(apply(&msgs[1]), Update { frame: 8, last: false, shown: true });
        assert_eq!(fb.ui().unwrap().dirty, Some(Rect { x: 0, y: 0, w: 16, h: 4 }));
        assert!(apply(&msgs[2]).shown);
        assert_eq!(apply(&msgs[3]), Update { frame: 8, last: true, shown: true });
        let shown = fb.ui().unwrap();
        assert_eq!(shown.dirty, Some(Rect { x: 0, y: 0, w: 32, h: 4 }));
        assert_eq!([0, 8, 16, 24].map(|x| shown.px.as_slice()[x * 4]), [1, 2, 3, 4]);
        drop(shown);
        // The one after that is whole again.
        assert!(!apply(&messages(9, w, h, &[solid(0, 0, 1, 1, 1), solid(0, 0, 1, 1, 2)])[0]).shown);
    }

    #[test]
    fn places_far_apart_are_told_apart() {
        let r = |x, y, w, h| Rect { x, y, w, h };
        let mut fb = Framebuffer::new(640, 640);
        // Tiles side by side are one part, a whole screen of them too.
        fb.note(&Vec::from_iter((0..100).map(|i| r(i % 10 * 64, i / 10 * 64, 64, 64))));
        assert_eq!((fb.dirty, &fb.parts[..]), (Some(r(0, 0, 640, 640)), &[r(0, 0, 640, 640)][..]));
        // A line of text and a status bar are two, also when they come one after the other,
        // until the window has looked.
        fb.dirty = None;
        fb.note(&[r(64, 64, 64, 64), r(128, 64, 64, 64)]);
        fb.note(&[r(0, 576, 640, 64)]);
        assert_eq!((fb.dirty, &fb.parts[..]), (Some(r(0, 64, 640, 576)), &[r(64, 64, 128, 64), r(0, 576, 640, 64)][..]));
        // Of many places none is left out, but they are not all told apart.
        fb.dirty = None;
        let places = Vec::from_iter((0..100).map(|i| r(i * 37 % 100 * 6, i * 61 % 100 * 6, 5, 5)));
        fb.note(&places);
        assert_eq!(fb.parts.len(), MAX_PARTS);
        assert!(places.iter().all(|p| fb.parts.iter().any(|part| part.union(*p) == *part)));
        assert_eq!(fb.dirty, fb.parts.iter().copied().reduce(Rect::union));
    }

    #[test]
    fn the_old_picture_stays_until_one_of_the_new_size_is_there() {
        let fb = FrameLock::new(Framebuffer::new(4, 4));
        let mut td = TileDecoder::new().unwrap();
        let sizes = Mutex::new(Vec::new());
        let mut apply = |m: &[u8], live: bool| td.apply(m, &fb, || live, |fb| lock(&sizes).push((fb.w, fb.h)));
        let whole = |w: usize, h: usize, v: u8| messages(1, w, h, &[solid(0, 0, w, h / 2, v), solid(0, h / 2, w, h - h / 2, v)]);
        for m in whole(4, 4, 5) {
            apply(&m, true).unwrap().unwrap();
        }
        fb.ui().unwrap().resized = false;
        let bigger = whole(16, 8, 30);
        assert!(!apply(&bigger[0], true).unwrap().unwrap().shown);
        {
            let fb = fb.ui().unwrap();
            assert!((fb.w, fb.h, fb.resized) == (4, 4, false) && fb.px.as_slice()[0] == 5);
        }
        assert!(lock(&sizes).is_empty());
        assert!(apply(&bigger[1], true).unwrap().unwrap().shown);
        {
            let fb = fb.ui().unwrap();
            assert_eq!((fb.w, fb.h, fb.resized, fb.dirty), (16, 8, true, Some(Rect { x: 0, y: 0, w: 16, h: 8 })));
            assert_eq!(fb.px.as_slice(), [30, 30, 30, 255].repeat(16 * 8));
        }
        assert_eq!(*lock(&sizes), [(16, 8)]);
        // A session that is over neither draws nor changes the size.
        assert_eq!(apply(&whole(16, 8, 9)[1], false).unwrap(), None);
        assert_eq!(apply(&whole(4, 4, 9)[1], false).unwrap(), None);
        assert!(apply(&whole(8192, 8193, 9)[1], true).is_err());
        let fb = fb.ui().unwrap();
        assert!((fb.w, fb.h) == (16, 8) && fb.px.as_slice()[4 * 16 * 7] == 30);
    }

    #[test]
    fn a_host_cannot_keep_the_decoder_busy() {
        let (w, h) = (16, 16);
        let fb = FrameLock::new(Framebuffer::new(w, h));
        let mut td = TileDecoder::new().unwrap();
        // Two whole screens per message, as fast as the decoder goes.
        let msg = codec::pack(1, w, h, &[solid(0, 0, w, h, 1), solid(0, 0, w, h, 2)]).remove(0);
        let r = (0..100_000).try_for_each(|_| td.apply(&msg[1..], &fb, || true, |_| {}).map(drop));
        assert!(r.is_err_and(|e| e.to_string().contains("far more screen updates")));
    }

    #[test]
    fn a_silent_link_is_given_up() {
        let (t0, w0) = (Instant::now(), SystemTime::now());
        let secs = Duration::from_secs;
        // Looks twice a second; silent since `t0`.
        let given_up = |p: &mut Patience, from: u64, to: u64, silence: &dyn Fn(Duration) -> Duration| {
            (from * 2..to * 2).map(|i| Duration::from_millis(i * 500)).find(|&d| p.over(t0 + d, w0 + d, silence(d)))
        };
        let patience = || Patience { end: DEAD_AFTER, looked: w0, awake: None };
        assert_eq!(given_up(&mut patience(), 0, 60, &|d| d), Some(DEAD_AFTER));
        assert_eq!(given_up(&mut patience(), 0, 60, &|d| secs(d.as_secs() % 14)), None);
        // The computer slept for an hour. The host has `AWAKE_FOR` to be heard...
        let mut p = patience();
        assert_eq!(given_up(&mut p, 0, 3, &|_| Duration::ZERO), None);
        assert_eq!(given_up(&mut p, 3600, 3700, &|d| d - secs(3)), Some(secs(3600) + AWAKE_FOR));
        // ...or the link is as good as before.
        let mut p = patience();
        assert_eq!(given_up(&mut p, 0, 3, &|_| Duration::ZERO), None);
        let heard = |d: Duration| if d < secs(3602) { d - secs(3) } else { d - secs(3602) };
        assert_eq!(given_up(&mut p, 3600, 3700, &heard), Some(secs(3602) + DEAD_AFTER));
        // The clock was set back, or runs while `Instant` stood still (Linux and macOS asleep).
        let mut p = patience();
        assert!(!p.over(t0 + secs(1), w0 - secs(9999), secs(1)));
        assert!(!p.over(t0 + secs(2), w0 + secs(9999), secs(2)));
        assert!(!p.over(t0 + secs(5), w0 + secs(10002), secs(5)));
        assert!(p.over(t0 + secs(6), w0 + secs(10003), secs(6)));
    }

    #[test]
    fn part_of_a_message_is_a_sign_of_life() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let s = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let mut host = l.accept().unwrap().0;
        let pulse = Arc::new(Pulse::default());
        let mut stream = Heard { s, pulse: pulse.clone() };
        // One byte, 100 ms after the reader began to wait for it: how long the silence was then.
        let mut one = || {
            std::thread::scope(|s| {
                let reading = s.spawn(|| stream.read(&mut [0; 16]).unwrap());
                std::thread::sleep(Duration::from_millis(100));
                let silence = pulse.silence();
                std::io::Write::write_all(&mut host, &[7]).unwrap();
                assert_eq!(reading.join().unwrap(), 1);
                silence
            })
        };
        assert!(one() >= Duration::from_millis(50));
        // What the reader does with it says nothing of the host, however long it takes...
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(pulse.silence(), Duration::ZERO);
        // ...and none of that counts once it waits again.
        let t = Instant::now();
        let silence = one();
        assert!(silence >= Duration::from_millis(50) && silence <= t.elapsed(), "{silence:?}");
    }

    #[test]
    fn files_are_saved_while_the_session_goes_on() {
        let saved = &Mutex::new(Vec::new());
        let (disk, ready) = std::sync::mpsc::channel();
        let end = saving(
            move |files| {
                while let Some(m) = files.take() {
                    ready.recv().unwrap();
                    lock(saved).push(match m {
                        Arrived::Begin { id, size, name } => format!("{id}: {name}, {size} bytes"),
                        Arrived::Data { id, data } => format!("{id}: {data:?}"),
                        Arrived::End { id, sha256 } => format!("{id}: {}", sha256[0]),
                    });
                }
            },
            |files| {
                files.leave(ServerMsg::FileBegin { id: 4, size: 2, name: "a".into() }).unwrap();
                files.leave(ServerMsg::FileData { id: 4, data: &[1, 2] }).unwrap();
                files.leave(ServerMsg::FileEnd { id: 4, sha256: [9; 32] }).unwrap();
                // The disk has done nothing yet, and the reader goes on.
                assert!(lock(saved).is_empty());
                (0..3).for_each(|_| disk.send(()).unwrap());
                "over"
            },
        );
        // All that came is dealt with by the end.
        assert_eq!(end.unwrap(), "over");
        assert_eq!(*lock(saved), ["4: a, 2 bytes", "4: [1, 2]", "4: 9"]);
        // A thread that saves nothing more says so, instead of having the reader wait for ever.
        let r = saving(
            |_| (),
            |files| {
                let t = Instant::now();
                while files.leave(ServerMsg::FileEnd { id: 1, sha256: [0; 32] }).is_ok() {
                    assert!(t.elapsed() < Duration::from_secs(20));
                }
            },
        );
        assert!(r.is_ok());
    }

    #[test]
    fn the_watch_pings_and_tells_of_silence() {
        let (out, pulse) = (OutQueue::default(), Pulse::default());
        assert_eq!((pulse.rtt_ms(), pulse.quiet()), (None, None));
        let told = Mutex::new(Vec::new());
        std::thread::scope(|s| {
            let watching = s.spawn(|| watch(&out, &pulse, F_FILE_FLOW, |q| lock(&told).push(q)));
            let Next::Msg(ClientMsg::Ping(t)) = out.next(Duration::from_secs(20)) else { panic!("no ping") };
            pulse.pong(t);
            assert!(pulse.rtt_ms().is_some_and(|ms| ms < 20_000));
            // From the future: not an answer to anything.
            pulse.pong(u64::MAX - 1);
            assert!(pulse.rtt_ms().is_some_and(|ms| ms < 20_000));
            let t = Instant::now();
            while lock(&told).is_empty() {
                assert!(t.elapsed() < Duration::from_secs(20), "the silence went untold");
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(lock(&told)[0].is_some_and(|q| q >= QUIET_AFTER.as_secs()));
            pulse.waiting.store(BUSY, Ordering::Relaxed);
            while lock(&told).last() != Some(&None) {
                assert!(t.elapsed() < Duration::from_secs(20), "the end of the silence went untold");
                std::thread::sleep(Duration::from_millis(20));
            }
            // It ends with the session.
            out.close();
            assert!(!watching.join().unwrap());
        });
    }

    #[test]
    fn size_changes_are_paced() {
        let t0 = Instant::now();
        let mut p = ResizePacer::new(t0);
        for _ in 0..RESIZE_BURST {
            assert_eq!(p.wait(t0), Duration::ZERO);
        }
        // Beyond the burst, one per `RESIZE_GAP`, never a longer wait than that.
        assert_eq!(p.wait(t0), RESIZE_GAP);
        assert_eq!(p.wait(t0 + RESIZE_GAP), RESIZE_GAP);
        assert_eq!(p.wait(t0 + RESIZE_GAP * 3), Duration::ZERO);
        assert_eq!(p.wait(t0 + RESIZE_GAP * 3), RESIZE_GAP);
        // A quiet host earns its burst back.
        let later = t0 + RESIZE_GAP * 100;
        for _ in 0..RESIZE_BURST {
            assert_eq!(p.wait(later), Duration::ZERO);
        }
        assert!(p.wait(later) > Duration::ZERO);
    }

    #[test]
    fn frame_lock_lets_a_waiting_ui_in_first() {
        let fb = Arc::new(FrameLock::new(0u32));
        // The UI thread announced that it waits (as `ui` does while blocked on the mutex).
        fb.ui_waiting.store(true, Ordering::SeqCst);
        let t = Instant::now();
        let reader = {
            let fb = fb.clone();
            std::thread::spawn(move || *fb.reader().unwrap() += 1)
        };
        std::thread::sleep(UI_FIRST_FOR / 5);
        // (Unless this thread slept so long that the reader stopped deferring.)
        assert!(!reader.is_finished() || t.elapsed() >= UI_FIRST_FOR, "the reader went ahead of the waiting UI thread");
        *fb.ui().unwrap() += 10;
        reader.join().unwrap();
        assert_eq!(*fb.ui().unwrap(), 11);
        assert!(!fb.ui_waiting.load(Ordering::SeqCst));
        // A UI thread that never takes its turn delays the reader only briefly.
        fb.ui_waiting.store(true, Ordering::SeqCst);
        let t = Instant::now();
        *fb.reader().unwrap() += 1;
        assert!(t.elapsed() >= UI_FIRST_FOR && t.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn reconnect_policy() {
        assert_eq!(classify_link_error(&Error::msg(channel::CLOSED)), EndKind::Closed);
        assert_eq!(classify_link_error(&"connection timed out".into()), EndKind::Network);
        assert_eq!(classify_link_error(&"An existing connection was forcibly closed (os error 10054)".into()), EndKind::Network);
        assert_eq!(classify_link_error(&"record authentication failed".into()), EndKind::Fatal);
        assert_eq!(classify_link_error(&"invalid record length 3".into()), EndKind::Fatal);

        let long = Duration::from_secs(3600);
        let short = Duration::from_secs(2);
        assert!(should_reconnect(EndKind::Network, short, true, Some(Duration::ZERO)));
        assert!(!should_reconnect(EndKind::Fatal, long, false, None));
        assert!(should_reconnect(EndKind::Closed, long, false, None));
        assert!(should_reconnect(EndKind::Closed, short, false, Some(Duration::from_secs(60))));
        // Announced end, or kicked again right after reconnecting: stop.
        assert!(!should_reconnect(EndKind::Closed, long, false, Some(Duration::from_secs(1))));
        assert!(!should_reconnect(EndKind::Closed, short, true, None));
        assert!(should_reconnect(EndKind::Closed, long, true, None));

        let delays: Vec<u64> = (0..9).map(|a| reconnect_delay(a).as_secs()).collect();
        assert_eq!(delays, [1, 2, 4, 4, 4, 4, 4, 4, 4]);
        assert_eq!(reconnect_delay(u32::MAX).as_secs(), 4);

        assert!(!retryable(&"host failed authentication (wrong key, or someone is impersonating the host)".into()));
        assert!(!retryable(&"protocol version mismatch (peer 1, ours 2)".into()));
        assert!(retryable(&"cannot connect to 100.64.0.1:47300: refused".into()));
        assert!(retryable(&Error::msg(channel::CLOSED)));
        // Turned away because another viewer is using the host: stop.
        assert!(!retryable(&format!("{REFUSED}another viewer is using this host").into()));
        let ids: Vec<u64> = (0..4).map(|_| new_instance().unwrap()).collect();
        assert!(ids.iter().all(|&i| i != 0) && ids.windows(2).all(|w| w[0] != w[1]), "{ids:?}");
    }

    #[test]
    fn failures_are_told_apart_whatever_language_the_system_speaks() {
        for (e, want) in [
            ("cannot connect to 100.64.0.1:47300: connection timed out", Failure::NoAnswer),
            ("cannot connect to 100.64.0.1:47300: 연결된 호스트에서 응답이 없습니다. (os error 10060)", Failure::NoAnswer),
            ("cannot connect to 100.64.0.1:47300: No route to host (os error 113)", Failure::NoAnswer),
            ("cannot connect to [fd7a::1]:47300: Network is unreachable (os error 51)", Failure::NoAnswer),
            ("connection timed out", Failure::NoAnswer),
            ("cannot connect to 100.64.0.1:47300: 대상 컴퓨터에서 연결을 거부했습니다. (os error 10061)", Failure::NotSharing),
            ("cannot connect to 100.64.0.1:47300: Connection refused (os error 111)", Failure::NotSharing),
            ("cannot resolve pc: 알려진 호스트가 없습니다. (os error 11001)", Failure::NotFound),
            ("pc has no addresses", Failure::NotFound),
            ("host failed authentication (wrong key, or someone is impersonating the host)", Failure::WrongKey),
            ("protocol version mismatch (peer 2, ours 1)", Failure::Version),
            ("peer is not a safe-rdp endpoint", Failure::NotSafeRdp),
            (channel::CLOSED, Failure::TurnedAway),
            (&format!("{REFUSED}{NO_SCREEN}"), Failure::NoScreen),
            (&format!("{REFUSED}another reason"), Failure::Other),
            ("cannot connect to 100.64.0.1:47300: Access is denied. (os error 5)", Failure::Other),
            ("key unavailable: the screen is locked (os error 10061)", Failure::Other),
            ("", Failure::Other),
        ] {
            assert_eq!(failure(e), want, "{e}");
            // What trying again cannot mend is not tried again.
            let hopeless = matches!(want, Failure::WrongKey | Failure::Version | Failure::NotSafeRdp)
                || e.starts_with(KEY_UNAVAILABLE)
                || e.starts_with(REFUSED);
            assert_eq!(retryable(&e.into()), !hopeless, "{e}");
        }
    }

    const KEY: [u8; 32] = [0x6b; 32];

    /// A host for one connection, on a port the system picks: it answers the viewer's hello
    /// with its own, announcing `flags`, if `takes` the hello, and otherwise closes the
    /// connection as a host that cannot decode it does. Returns what the viewer sent.
    fn one_connection(flags: u32, takes: fn(&[u8]) -> bool) -> (String, std::thread::JoinHandle<Vec<Vec<u8>>>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let host = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let keys = channel::server_handshake(&mut s, &KEY).unwrap();
            let mut r = RecordReader::new(s.try_clone().unwrap(), keys.recv);
            let mut seen = vec![r.recv().unwrap().to_vec()];
            if takes(&seen[0]) {
                let mut b = Vec::new();
                ServerMsg::Hello { width: 64, height: 48, flags, monitor: 0, monitors: vec![], name: "linux-host".into() }.encode(&mut b);
                RecordWriter::new(s, keys.send).send(&b).unwrap();
                while let Ok(rec) = r.recv() {
                    seen.push(rec.to_vec());
                }
            }
            seen
        });
        (addr, host)
    }

    /// The viewer's records to a host announcing `flags` that `takes` its hello, and how its
    /// `connect` ended.
    fn exchange(flags: u32, takes: fn(&[u8]) -> bool, o: ViewerOptions) -> (Vec<Vec<u8>>, Result<()>) {
        let (addr, host) = one_connection(flags, takes);
        let r = connect(&addr, &o, &Secret(KEY)).map(drop);
        (host.join().unwrap(), r)
    }

    #[test]
    fn instances_go_only_to_hosts_that_take_them() {
        // A host of the published version decodes exactly five bytes, after replacing its
        // viewer; a newer one takes either hello and the instance message.
        let older: fn(&[u8]) -> bool = |h| h.len() == 5;
        let newer: fn(&[u8]) -> bool = |h| ClientMsg::decode(h).is_ok();
        let hello = |flags| vec![C_HELLO, 1, QUALITY_DEFAULT, MONITOR_DEFAULT, flags | HELLO_COPY | HELLO_FILE_FLOW];
        let mut named = Vec::new();
        ClientMsg::Instance(9).encode(&mut named);
        let first = || ViewerOptions { instance: 9, ..ViewerOptions::default() };
        let reconnect = |instance_in_hello| ViewerOptions { instance: 9, reconnect: true, instance_in_hello, ..ViewerOptions::default() };

        // An older host gets the five bytes it takes, also from a viewer that has an instance.
        let (seen, r) = exchange(F_FILES, older, first());
        assert!(r.is_ok() && seen == [hello(0)], "{seen:?}");
        let (seen, r) = exchange(F_FILES, older, reconnect(false));
        assert!(r.is_ok() && seen == [hello(HELLO_RECONNECT)], "{seen:?}");
        // One that has taken the place of a newer host rejects the instance: the error says so,
        // and the next attempt leaves it out.
        let (seen, r) = exchange(F_FILES, older, reconnect(true));
        let e = r.unwrap_err();
        assert!(e.to_string() == HELLO_UNANSWERED && retryable(&e), "{e}");
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].len(), 13);

        // A newer host is told the instance after the hellos, or in a reconnect's hello.
        let (seen, r) = exchange(F_FILES | F_INSTANCE, newer, first());
        assert!(r.is_ok() && seen == [hello(0), named], "{seen:?}");
        let (seen, r) = exchange(F_FILES | F_INSTANCE, newer, reconnect(true));
        assert!(r.is_ok() && seen.len() == 1, "{seen:?}");
        let flags = HELLO_RECONNECT | HELLO_COPY | HELLO_FILE_FLOW;
        let want = ClientMsg::Hello { downscale: 1, quality: QUALITY_DEFAULT, monitor: MONITOR_DEFAULT, flags, instance: 9 };
        assert_eq!(ClientMsg::decode(&seen[0]).unwrap(), want);
        // A viewer without an instance (Linux viewer, probe) names nothing.
        let (seen, r) = exchange(F_FILES | F_INSTANCE, newer, ViewerOptions::default());
        assert!(r.is_ok() && seen == [hello(0)], "{seen:?}");
        // And a five-byte hello closed unanswered is an ordinary close.
        let (_, r) = exchange(F_FILES, |_| false, first());
        assert_eq!(r.unwrap_err().to_string(), channel::CLOSED);
    }

    /// A host for one connection that takes the viewer's hello, then announces a first record
    /// as long as any may be, or (`trickle`) sends its hello a byte every 100 ms.
    fn slow_host(trickle: bool) -> (SocketAddr, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let host = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let keys = channel::server_handshake(&mut s, &KEY).unwrap();
            RecordReader::new(s.try_clone().unwrap(), keys.recv).recv().unwrap();
            if !trickle {
                s.write_all(&(channel::MAX_RECORD as u32).to_le_bytes()).unwrap();
                // Until the viewer hangs up.
                let _ = s.read(&mut [0u8; 1]);
                return;
            }
            let (mut b, mut rec) = (Vec::new(), Vec::new());
            ServerMsg::Hello { width: 64, height: 48, flags: 0, monitor: 0, monitors: vec![], name: "slow".into() }.encode(&mut b);
            RecordWriter::new(&mut rec, keys.send).send(&b).unwrap();
            for byte in rec {
                if s.write_all(&[byte]).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        (addr, host)
    }

    #[test]
    fn the_hosts_first_answer_is_due_by_a_deadline_and_no_longer_than_any() {
        assert_eq!(MAX_FIRST, 1 + 4096);
        // A first record announced as long as any record may be: refused as soon as its length
        // is in, the 32 MiB neither waited for nor allocated.
        let (addr, host) = slow_host(false);
        let t = Instant::now();
        let e = connect(&addr.to_string(), &ViewerOptions::default(), &Secret(KEY)).err().expect("a 32 MiB answer was waited for");
        let e = e.to_string();
        assert!(e.starts_with("invalid record length") && t.elapsed() < Duration::from_secs(2), "{e} after {:?}", t.elapsed());
        host.join().unwrap();
        // A hello trickled a byte at a time, never quiet for a read's timeout: cut off at the
        // deadline, so a reconnect attempt cannot hang on it.
        let (addr, host) = slow_host(true);
        let stream = TcpStream::connect(addr).unwrap();
        let t = Instant::now();
        let r = greet(stream, addr, &ViewerOptions::default(), &Secret(KEY), t + Duration::from_millis(800));
        let took = t.elapsed();
        let e = r.err().expect("a trickled answer was taken").to_string();
        assert!(e.contains("timed out"), "{e}");
        assert!(took >= Duration::from_millis(700) && took < Duration::from_secs(3), "{took:?}");
        host.join().unwrap();
    }

    #[test]
    fn meters_and_formatting() {
        let t0 = Instant::now();
        let mut m = RateMeter::new(t0);
        assert_eq!(m.update(t0 + Duration::from_millis(500), 10, 1000), None);
        let (fps, mbps) = m.update(t0 + Duration::from_secs(2), 60, 2_000_000).unwrap();
        assert!((fps - 30.0).abs() < 1e-9 && (mbps - 8.0).abs() < 1e-9);
        // Counters of a new session start again from zero.
        let (fps, _) = m.update(t0 + Duration::from_secs(3), 5, 0).unwrap();
        assert_eq!(fps, 0.0);

        assert_eq!(stats_text(Some(12), 29.6, 4.26), "12 ms · 30 fps · 4.3 Mbit/s");
        assert_eq!(stats_text(None, 0.0, 123.4), "– ms · 0 fps · 123 Mbit/s");
        assert_eq!(percent(1, 3), 33);
        assert_eq!(percent(5, 0), 100);
        assert_eq!(percent(u64::MAX, u64::MAX), 100);
    }

    #[test]
    fn screen_size_limits() {
        assert!(check_screen_size(1920, 1080).is_ok());
        assert!(check_screen_size(2 * 7680, 4320).is_ok());
        assert!(check_screen_size(8192, 8192).is_ok());
        assert!(check_screen_size(0, 1080).is_err() && check_screen_size(1920, 0).is_err());
        assert!(check_screen_size(8193, 8192).is_err());
        assert!(check_screen_size(65535, 65535).is_err());
    }
}
