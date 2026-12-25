//! X11 screen capture and cursor-shape tracking.
//!
//! Frames come from MIT-SHM (`ShmGetImage` into a shared segment) when the server is local,
//! otherwise from `GetImage` over the socket. With MIT-SHM the server also says where it drew
//! (DAMAGE), so that a still screen is left alone and of a changed one only those rows are
//! read. The cursor shape is followed through XFIXES cursor-change events and the names cursor
//! themes give their cursors.

use super::mem::LockedBuf;
use super::x11::{Conn, Event, Ext, ShmSegment, Target, wait_readable};
use crate::codec::Rect;
use crate::log;
use crate::proto::Cursor;
pub use crate::screen::{Area, MonitorSel};
use crate::util::Result;
use std::ops::Range;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Rows between two changed places that are read along with them rather than left out.
const ROW_GAP: usize = 32;
/// Changed places remembered for `Capturer::changes`; beyond that, everything has changed.
const MAX_CHANGES: usize = 4096;
/// How long a program that has begun to draw gets to finish.
const SETTLE: Duration = Duration::from_millis(2);
/// How often some rows of the screen are compared with the picture, and how many: every row of
/// a 4K screen within 4 s.
const CHECK_EVERY: Duration = Duration::from_millis(100);
const CHECK_ROWS: usize = 64;
/// How many looks in a row must find those rows different, with no report coming in, for the
/// server not to be relied on any more. A driver may draw a moment before it reports.
const CHECK_LOOKS: u32 = 10;

/// Connection for monitor queries from `monitors()` / `resolve()` (re-opened after errors).
static QUERY: Mutex<Option<Conn>> = Mutex::new(None);

fn with_query<T>(f: impl Fn(&mut Conn) -> Result<T>) -> Result<T> {
    static LAST_ERROR: Mutex<String> = Mutex::new(String::new());
    let mut conn = QUERY.lock().unwrap_or_else(|e| e.into_inner());
    let mut attempt = || -> Result<T> {
        if conn.is_none() {
            *conn = Some(Conn::connect(&Target::from_env()?)?);
        }
        let r = f(conn.as_mut().unwrap());
        if r.is_err() {
            *conn = None;
        }
        r
    };
    let r = attempt().or_else(|_| attempt());
    if let Err(e) = &r {
        let mut last = LAST_ERROR.lock().unwrap_or_else(|e| e.into_inner());
        if *last != e.to_string() {
            log!("X display unavailable: {e}");
            *last = e.to_string();
        }
    }
    r
}

fn root_area(c: &mut Conn) -> Result<Area> {
    let root = c.root();
    let g = c.get_geometry(root)?;
    Ok(Area { left: 0, top: 0, width: g.width as i32, height: g.height as i32 })
}

/// Monitors on `c`, primary first, then left-to-right; the whole root window if the server
/// knows no monitors.
pub fn monitors_on(c: &mut Conn) -> Result<Vec<Area>> {
    let mut list = c.monitors()?;
    list.retain(|m| m.width > 0 && m.height > 0);
    list.sort_by_key(|m| (!m.primary, m.x, m.y));
    if list.is_empty() {
        return Ok(vec![root_area(c)?]);
    }
    Ok(list.iter().map(|m| Area { left: m.x as i32, top: m.y as i32, width: m.width as i32, height: m.height as i32 }).collect())
}

/// The area `sel` covers on `c`, clipped to the root window.
pub fn resolve_on(c: &mut Conn, sel: MonitorSel) -> Result<Option<Area>> {
    let root = root_area(c)?;
    let a = match sel {
        MonitorSel::All => root,
        MonitorSel::Primary => match monitors_on(c)?.first() {
            Some(&a) => a,
            None => return Ok(None),
        },
        MonitorSel::Index(i) => match monitors_on(c)?.get(i) {
            Some(&a) => a,
            None => return Ok(None),
        },
    };
    Ok(clip(a, root))
}

/// `a` clipped to `root`, if anything usable (and within the wire's 16-bit sizes) remains.
fn clip(a: Area, root: Area) -> Option<Area> {
    let (l, t) = (a.left.max(0), a.top.max(0));
    let r = (a.left + a.width).min(root.width);
    let b = (a.top + a.height).min(root.height);
    let c = Area { left: l, top: t, width: r - l, height: b - t };
    (c.width > 0 && c.height > 0 && c.width <= 0xffff && c.height <= 0xffff && l <= i16::MAX as i32 && t <= i16::MAX as i32).then_some(c)
}

/// Monitors with the primary first, then left-to-right.
pub fn monitors() -> Vec<Area> {
    with_query(monitors_on).unwrap_or_default()
}

pub fn resolve(sel: MonitorSel) -> Option<Area> {
    with_query(|c| resolve_on(c, sel)).ok().flatten()
}

/// The part of `r` within `area`, as seen from the corner of `area`.
fn within(r: Area, area: Area) -> Option<Rect> {
    let (left, top) = ((r.left - area.left).max(0), (r.top - area.top).max(0));
    let right = (r.left + r.width - area.left).min(area.width);
    let bottom = (r.top + r.height - area.top).min(area.height);
    (left < right && top < bottom).then(|| Rect {
        x: left as usize,
        y: top as usize,
        w: (right - left) as usize,
        h: (bottom - top) as usize,
    })
}

/// The rows `rects` lie in, from top to bottom, in as few stretches as `ROW_GAP` allows.
fn rows(rects: &[Rect]) -> Vec<Range<usize>> {
    let mut rows: Vec<Range<usize>> = rects.iter().map(|r| r.y..r.y + r.h).collect();
    rows.sort_by_key(|r| r.start);
    rows.dedup_by(|next, last| {
        let close = next.start <= last.end + ROW_GAP;
        if close {
            last.end = last.end.max(next.end);
        }
        close
    });
    rows
}

/// What the X server reports about its screen (DAMAGE).
///
/// Some drivers do not report what programs draw without the server (OpenGL). The screen is
/// therefore polled until a first change has been reported, and from then on some rows of it
/// are still compared with the picture now and then (`Capturer::check`).
struct Watch {
    damage: Ext,
    xfixes: Ext,
    /// The damage object of the root window, and the region it is emptied into.
    id: u32,
    region: u32,
    /// Reports so far. The first comes with the damage object, whatever the driver.
    reports: u32,
    /// Something was reported that has not been read yet.
    pending: bool,
    /// The cursor changed its shape.
    cursor: bool,
    /// The rows to compare next, when some were compared last, and how many looks have found
    /// them different.
    row: usize,
    checked: Instant,
    looks: u32,
}

impl Watch {
    /// None if the server lacks DAMAGE or XFIXES.
    fn new(conn: &mut Conn) -> Result<Option<Watch>> {
        let (Some(damage), Some(xfixes)) = (conn.damage()?, conn.xfixes()?) else { return Ok(None) };
        let root = conn.root();
        let (id, region) = (conn.create_damage(damage, root)?, conn.create_region(xfixes)?);
        conn.select_cursor_input(xfixes)?;
        conn.sync_since(0)?;
        let (reports, looks) = (0, 0);
        Ok(Some(Watch { damage, xfixes, id, region, reports, pending: false, cursor: false, row: 0, checked: Instant::now(), looks }))
    }
}

/// Screen source for one area of the root window.
pub struct Capturer {
    conn: Conn,
    area: Area,
    /// The picture as the server has it, and behind it room for the rows `check` compares.
    shm: Option<(Ext, ShmSegment)>,
    /// Server-format image, when it must be converted and does not come through SHM.
    raw: LockedBuf,
    /// BGRA output; empty when the SHM segment already holds BGRX pixels.
    out: LockedBuf,
    /// None: every frame is read whole.
    watch: Option<Watch>,
    /// Where the picture changed since the encoder last asked (None: anywhere).
    changes: Option<Vec<Rect>>,
}

impl Capturer {
    /// Opens a source for `area` (already resolved from `sel`) on this process's display.
    pub fn open(_sel: MonitorSel, area: Area) -> Result<Capturer> {
        Capturer::open_on(&Target::from_env()?, area)
    }

    pub fn open_on(target: &Target, area: Area) -> Result<Capturer> {
        if area.width <= 0 || area.height <= 0 || area.width > 0xffff || area.height > 0xffff {
            crate::bail!("invalid capture area {}x{}", area.width, area.height);
        }
        let mut conn = Conn::connect(target)?;
        let fmt = conn.setup.format;
        let (w, h) = (area.width as usize, area.height as usize);
        let image_len = fmt.row_bytes(w) * (h + CHECK_ROWS);
        let shm = match conn.shm() {
            Ok(Some(ext)) => match ShmSegment::new(&mut conn, ext, image_len) {
                Ok(seg) => Some((ext, seg)),
                Err(e) => {
                    log!("MIT-SHM unavailable ({e}); capturing over the X socket");
                    None
                }
            },
            _ => None,
        };
        let mut c = Capturer { conn, area, shm, raw: LockedBuf::new(0), out: LockedBuf::new(0), watch: None, changes: None };
        c.allocate();
        if let Err(e) = c.grab_all() {
            if c.shm.is_none() {
                return Err(e);
            }
            log!("MIT-SHM capture failed ({e}); capturing over the X socket");
            c.drop_shm();
            c.grab_all()?;
        }
        if c.shm.is_some() {
            c.watch = Watch::new(&mut c.conn).unwrap_or_else(|e| {
                log!("the X server cannot report changes ({e}); reading the whole screen each time");
                None
            });
        }
        Ok(c)
    }

    fn allocate(&mut self) {
        let fmt = self.conn.setup.format;
        let (w, h) = (self.area.width as usize, self.area.height as usize);
        let direct_shm = self.shm.is_some() && fmt.is_bgrx();
        self.out = LockedBuf::new(if direct_shm { 0 } else { w * h * 4 });
        self.raw = LockedBuf::new(if self.shm.is_none() && !fmt.is_bgrx() { fmt.row_bytes(w) * h } else { 0 });
    }

    fn drop_shm(&mut self) {
        self.unwatch();
        if let Some((ext, seg)) = self.shm.take() {
            seg.detach(&mut self.conn, ext);
        }
        self.allocate();
    }

    fn unwatch(&mut self) {
        if let Some(w) = self.watch.take() {
            let _ = self.conn.destroy_damage(w.damage, w.id);
        }
    }

    fn grab_all(&mut self) -> Result<()> {
        self.grab(std::slice::from_ref(&(0..self.area.height as usize)))
    }

    /// Reads `rows` of the area from the screen into the picture.
    fn grab(&mut self, rows: &[Range<usize>]) -> Result<()> {
        let (x, w) = (self.area.left as i16, self.area.width as usize);
        let top = self.area.top as usize;
        let y = |r: &Range<usize>| (top + r.start) as i16;
        let root = self.conn.root();
        let fmt = self.conn.setup.format;
        let stride = fmt.row_bytes(w);
        let bytes = |r: &Range<usize>| r.start * stride..r.end * stride;
        let image = match &self.shm {
            Some((ext, seg)) => {
                // All asked for at once, so that they show about the same moment.
                let mut asked = Vec::with_capacity(rows.len());
                for r in rows {
                    let at = bytes(r).start;
                    asked.push(self.conn.shm_get_image(*ext, root, x, y(r), w as u16, r.len() as u16, seg.seg, at)?);
                }
                for seq in asked {
                    self.conn.shm_image(seq)?;
                }
                seg.as_slice()
            }
            None => {
                let image = if fmt.is_bgrx() { &mut self.out } else { &mut self.raw };
                for r in rows {
                    self.conn.get_image(root, x, y(r), w as u16, r.len() as u16, &mut image.as_mut_slice()[bytes(r)])?;
                }
                self.raw.as_slice()
            }
        };
        if !fmt.is_bgrx() {
            for r in rows {
                fmt.to_bgra(&image[bytes(r)], w, r.len(), &mut self.out.as_mut_slice()[r.start * w * 4..r.end * w * 4]);
            }
        }
        Ok(())
    }

    /// Notes what the server has reported so far.
    fn listen(&mut self) -> Result<()> {
        let Some(w) = &mut self.watch else { return Ok(()) };
        self.conn.read_pending()?;
        while let Some(event) = self.conn.poll_event()? {
            let Event::Other(raw) = event else { continue };
            // From the server only, not sent by a client (bit 0x80).
            if raw[0] == w.damage.first_event {
                w.reports = w.reports.saturating_add(1);
                w.pending = true;
            } else if raw[0] == w.xfixes.first_event.wrapping_add(1) {
                w.cursor = true; // XFixesCursorNotify
            }
        }
        Ok(())
    }

    /// Where the server drew since the last time. To be asked before the pixels are read: what
    /// is drawn from then on is reported again.
    fn drawn(&mut self) -> Result<Vec<Area>> {
        let Some(w) = self.watch.as_mut().filter(|w| w.pending) else { return Ok(Vec::new()) };
        w.pending = false;
        self.conn.take_damage(w.damage, w.id, w.xfixes, w.region)
    }

    /// Reads the rows that were drawn on; false if there are none.
    fn read_drawn(&mut self) -> Result<bool> {
        let rects: Vec<Rect> = self.drawn()?.into_iter().filter_map(|r| within(r, self.area)).collect();
        if rects.is_empty() {
            return Ok(false);
        }
        self.grab(&rows(&rects))?;
        match &mut self.changes {
            Some(known) if known.len() + rects.len() <= MAX_CHANGES => known.extend(rects),
            all => *all = None,
        }
        Ok(true)
    }

    /// Reads everything, whatever was reported.
    fn read_all(&mut self) -> Result<()> {
        self.drawn()?;
        self.grab_all()?;
        self.changes = None;
        Ok(())
    }

    /// Compares some rows of the screen with the picture, others each time. False once they
    /// differ and stay different without a report: the server does not report everything.
    fn check(&mut self) -> Result<bool> {
        let (Some((ext, seg)), Some(w)) = (&self.shm, &mut self.watch) else { return Ok(true) };
        if w.looks == 0 && w.checked.elapsed() < CHECK_EVERY {
            return Ok(true);
        }
        w.checked = Instant::now();
        let a = self.area;
        let (height, n, row) = (a.height as usize, CHECK_ROWS.min(a.height as usize), w.row);
        let stride = self.conn.setup.format.row_bytes(a.width as usize);
        let (root, y) = (self.conn.root(), (a.top as usize + row) as i16);
        let seq = self.conn.shm_get_image(*ext, root, a.left as i16, y, a.width as u16, n as u16, seg.seg, height * stride)?;
        self.conn.shm_image(seq)?;
        let (picture, screen) = seg.as_slice().split_at(height * stride);
        let same = picture[row * stride..][..n * stride] == screen[..n * stride];
        // What was drawn before the rows were read has been reported by now.
        self.listen()?;
        let Some(w) = &mut self.watch else { return Ok(true) };
        if same || w.pending {
            w.looks = 0;
            w.row = if row + n < height { (row + n).min(height - n) } else { 0 };
            return Ok(true);
        }
        w.looks += 1;
        Ok(w.looks < CHECK_LOOKS)
    }

    /// X11 has nothing better to switch to.
    pub fn try_upgrade(&mut self, _sel: MonitorSel) -> bool {
        false
    }

    pub fn backend(&self) -> &'static str {
        if self.shm.is_some() { "X11-SHM" } else { "X11" }
    }

    pub fn area(&self) -> Area {
        self.area
    }

    /// X11 capture is polled, unless the server is known to report changes.
    pub fn waits_for_changes(&self) -> bool {
        self.watch.as_ref().is_some_and(|w| w.reports > 1)
    }

    /// Brings `pixels()` up to date. Ok(true): polled, or something changed. Ok(false): nothing
    /// did within `timeout_ms`, or only the shape of the cursor.
    pub fn next_frame(&mut self, timeout_ms: u32) -> Result<bool> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.into());
        self.listen()?;
        while self.waits_for_changes() {
            let changed = self.read_drawn()?;
            if !self.check()? {
                log!("the X server does not report all changes; reading the whole screen each time");
                self.unwatch();
                break;
            }
            let cursor = self.watch.as_mut().is_some_and(|w| std::mem::take(&mut w.cursor));
            let left = deadline.saturating_duration_since(Instant::now());
            if changed || cursor || left.is_zero() {
                return Ok(changed);
            }
            wait_readable(&[self.conn.fd()], left.as_micros().div_ceil(1000) as i32)?;
            self.listen()?;
            if self.watch.as_ref().is_some_and(|w| w.pending) {
                std::thread::sleep(SETTLE);
            }
        }
        self.read_all()?;
        Ok(true)
    }

    /// Where `pixels()` changed since the last call; None: anywhere.
    pub fn changes(&mut self) -> Option<Vec<Rect>> {
        self.changes.replace(Vec::new())
    }

    /// The most recent image: BGRA, top-down, `width*height*4` bytes.
    pub fn pixels(&self) -> &[u8] {
        match &self.shm {
            Some((_, seg)) if self.out.len() == 0 => {
                &seg.as_slice()[..self.area.width as usize * self.area.height as usize * 4]
            }
            _ => self.out.as_slice(),
        }
    }
}

impl Drop for Capturer {
    fn drop(&mut self) {
        if let Some((ext, seg)) = &self.shm {
            seg.detach(&mut self.conn, *ext);
        }
    }
}

/// Maps a cursor theme name (legacy X cursor-font names and CSS names) to a standard shape.
pub fn cursor_from_name(name: &str) -> Cursor {
    match name {
        "xterm" | "text" | "ibeam" | "vertical-text" => Cursor::IBeam,
        "watch" | "wait" | "clock" => Cursor::Wait,
        "left_ptr_watch" | "progress" | "half-busy" => Cursor::AppStarting,
        "crosshair" | "cross" | "tcross" | "cross_reverse" | "diamond_cross" | "cell" | "plus" => Cursor::Cross,
        "center_ptr" | "sb_up_arrow" | "up-arrow" | "up_arrow" => Cursor::UpArrow,
        "bottom_right_corner" | "top_left_corner" | "nwse-resize" | "nw-resize" | "se-resize" | "size_fdiag" => Cursor::SizeNwse,
        "bottom_left_corner" | "top_right_corner" | "nesw-resize" | "ne-resize" | "sw-resize" | "size_bdiag" => Cursor::SizeNesw,
        "sb_h_double_arrow" | "h_double_arrow" | "ew-resize" | "col-resize" | "left_side" | "right_side" | "e-resize" | "w-resize"
        | "size_hor" | "split_h" => Cursor::SizeWe,
        "sb_v_double_arrow" | "v_double_arrow" | "ns-resize" | "row-resize" | "top_side" | "bottom_side" | "n-resize" | "s-resize"
        | "size_ver" | "split_v" => Cursor::SizeNs,
        "fleur" | "move" | "all-scroll" | "size_all" | "grabbing" | "dnd-move" => Cursor::SizeAll,
        "not-allowed" | "crossed_circle" | "no-drop" | "forbidden" | "circle" | "dnd-none" => Cursor::No,
        "hand1" | "hand2" | "hand" | "pointer" | "pointing_hand" | "grab" | "openhand" => Cursor::Hand,
        "question_arrow" | "help" | "whats_this" | "left_ptr_help" | "dnd-ask" => Cursor::Help,
        _ => Cursor::Arrow,
    }
}

struct CursorState {
    conn: Conn,
    xfixes: Ext,
    current: Cursor,
    names: Vec<(u32, Cursor)>,
}

impl CursorState {
    fn open(target: &Target) -> Result<CursorState> {
        let mut conn = Conn::connect(target)?;
        let xfixes = conn.xfixes()?.ok_or("the X server lacks XFIXES")?;
        conn.select_cursor_input(xfixes)?;
        let name = conn.cursor(xfixes)?.0;
        let mut s = CursorState { conn, xfixes, current: Cursor::Arrow, names: Vec::new() };
        s.current = s.shape(name)?;
        Ok(s)
    }

    fn shape(&mut self, atom: u32) -> Result<Cursor> {
        if atom == 0 {
            // Programs hide the cursor by one without a name that shows nothing (a terminal
            // while one types, a video player).
            let (name, seen) = self.conn.cursor(self.xfixes)?;
            return Ok(if name == 0 && !seen { Cursor::Hidden } else { Cursor::Arrow });
        }
        if let Some(&(_, c)) = self.names.iter().find(|(a, _)| *a == atom) {
            return Ok(c);
        }
        // An atom the server does not know is no reason to stop tracking the cursor.
        let c = self.conn.atom_name(atom)?.map_or(Cursor::Arrow, |name| cursor_from_name(&name));
        if self.names.len() < 256 {
            self.names.push((atom, c));
        }
        Ok(c)
    }

    /// Applies cursor-change events received so far.
    fn update(&mut self) -> Result<Cursor> {
        self.conn.read_pending()?;
        let notify = self.xfixes.first_event.wrapping_add(1); // XFixesCursorNotify
        while let Some(ev) = self.conn.poll_event()? {
            if let Event::Other(raw) = ev {
                // From the server only, not sent by a client (bit 0x80).
                if raw[0] == notify {
                    let name = u32::from_le_bytes([raw[16], raw[17], raw[18], raw[19]]);
                    self.current = self.shape(name)?;
                }
            }
        }
        Ok(self.current)
    }
}

/// Follows the shape of the X cursor (falls back to the arrow without XFIXES).
pub struct CursorTracker {
    state: Mutex<Option<CursorState>>,
}

impl CursorTracker {
    pub fn new() -> CursorTracker {
        CursorTracker::open(Target::from_env().ok())
    }

    #[cfg(test)]
    pub fn new_on(target: &Target) -> CursorTracker {
        CursorTracker::open(Some(target.clone()))
    }

    fn open(target: Option<Target>) -> CursorTracker {
        let state = target.and_then(|t| match CursorState::open(&t) {
            Ok(s) => Some(s),
            Err(e) => {
                log!("cursor shape tracking unavailable: {e}");
                None
            }
        });
        CursorTracker { state: Mutex::new(state) }
    }

    pub fn current(&self) -> Cursor {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match state.as_mut().map(CursorState::update) {
            Some(Ok(c)) => c,
            Some(Err(_)) => {
                *state = None;
                Cursor::Arrow
            }
            None => Cursor::Arrow,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::linux::input::Injector;
    use crate::platform::linux::x11::{self, Req};
    use crate::platform::linux::xvfb::VirtualDisplay;

    fn xsetroot(vd: &VirtualDisplay, color: &str) {
        let st = std::process::Command::new("xsetroot")
            .args(["-solid", color])
            .env("DISPLAY", vd.display_name())
            .env("XAUTHORITY", vd.xauthority())
            .status()
            .unwrap();
        assert!(st.success());
    }

    fn assert_solid(c: &Capturer, bgr: [u8; 3]) {
        let px = c.pixels();
        assert_eq!(px.len(), c.area().width as usize * c.area().height as usize * 4);
        assert!(px.as_chunks::<4>().0.iter().all(|p| p[..3] == bgr), "first pixel {:?}", &px[..4]);
    }

    #[test]
    #[ignore = "needs Xvfb and xsetroot; run on the Linux test host with --ignored"]
    fn captures_root_window() {
        let vd = VirtualDisplay::spawn(Some(73), 320, 200, None).unwrap();
        let t = vd.target();
        let mut q = Conn::connect(&t).unwrap();
        assert_eq!(monitors_on(&mut q).unwrap(), vec![Area { left: 0, top: 0, width: 320, height: 200 }]);
        assert_eq!(resolve_on(&mut q, MonitorSel::All).unwrap(), Some(Area { left: 0, top: 0, width: 320, height: 200 }));
        assert_eq!(resolve_on(&mut q, MonitorSel::Index(1)).unwrap(), None);

        xsetroot(&vd, "#3366cc");
        let area = Area { left: 10, top: 20, width: 100, height: 50 };
        let mut c = Capturer::open_on(&t, area).unwrap();
        assert_eq!(c.backend(), "X11-SHM");
        assert_solid(&c, [0xcc, 0x66, 0x33]);

        xsetroot(&vd, "#10ff20");
        assert!(c.next_frame(0).unwrap());
        assert_solid(&c, [0x20, 0xff, 0x10]);

        // The same through GetImage over the socket.
        c.drop_shm();
        assert_eq!(c.backend(), "X11");
        xsetroot(&vd, "#806040");
        c.next_frame(0).unwrap();
        assert_solid(&c, [0x40, 0x60, 0x80]);

        // An area off the screen fails cleanly.
        assert!(Capturer::open_on(&t, Area { left: 300, top: 0, width: 100, height: 10 }).is_err());
    }

    /// Fills a rectangle of window `on`, which the server has done when this returns.
    fn paint(x: &mut Conn, on: u32, color: u32, (left, top, w, h): (i16, i16, u16, u16)) {
        let gc = x.create_gc(on, color).unwrap();
        x.fill_rectangle(on, gc, left, top, w, h).unwrap();
        x.free_gc(gc).unwrap();
        x.sync().unwrap();
    }

    /// What is on the screen in `area`, as another client sees it.
    fn on_screen(x: &mut Conn, area: Area) -> Vec<u8> {
        let mut out = vec![0; area.width as usize * area.height as usize * 4];
        let root = x.root();
        x.get_image(root, area.left as i16, area.top as i16, area.width as u16, area.height as u16, &mut out).unwrap();
        out
    }

    #[test]
    #[ignore = "needs Xvfb; run on the Linux test host with --ignored"]
    fn reads_what_the_server_reports() {
        let vd = VirtualDisplay::spawn(Some(88), 800, 600, None).unwrap();
        let t = vd.target();
        let area = Area { left: 40, top: 30, width: 700, height: 500 };
        let mut x = Conn::connect(&t).unwrap();
        let root = x.root();
        let win = x.create_window(root, 100, 100, 300, 200, 1, x11::CW_BACK_PIXEL, &[0x808080]).unwrap();
        x.map_window(win).unwrap();
        x.sync().unwrap();

        // Polled until the server has reported a first change.
        let mut c = Capturer::open_on(&t, area).unwrap();
        for _ in 0..3 {
            assert!(c.next_frame(0).unwrap());
            assert!(!c.waits_for_changes());
            assert_eq!(c.changes(), None);
        }
        paint(&mut x, root, 0x112233, (50, 50, 10, 20));
        assert!(c.next_frame(0).unwrap());
        c.next_frame(50).unwrap();
        assert!(c.waits_for_changes());
        assert_eq!(c.changes(), Some(vec![Rect { x: 10, y: 20, w: 10, h: 20 }]));
        assert!(on_screen(&mut x, area) == c.pixels());

        // A still screen, one that changes elsewhere, and a moving pointer.
        let mut inj = Injector::on(t.clone());
        inj.set_area(Area { left: 0, top: 0, width: 800, height: 600 });
        let start = Instant::now();
        assert!(!c.next_frame(60).unwrap());
        assert!(start.elapsed() >= Duration::from_millis(60));
        paint(&mut x, root, 0x445566, (0, 0, 40, 600));
        inj.handle(&crate::proto::ClientMsg::MouseMove { x: 400, y: 300 });
        x.sync().unwrap();
        assert!(!c.next_frame(60).unwrap());
        assert_eq!(c.changes(), Some(vec![]));

        // A change ends the wait, and so does another cursor, which is no change.
        let later = |f: Box<dyn FnOnce(&mut Conn) + Send>| {
            let mut x = Conn::connect(&t).unwrap();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                f(&mut x);
            })
        };
        let start = Instant::now();
        let painter = later(Box::new(move |x| paint(x, win, 0xff8800, (0, 0, 300, 5))));
        assert!(c.next_frame(20_000).unwrap());
        painter.join().unwrap();
        assert_eq!(c.changes(), Some(vec![Rect { x: 60, y: 70, w: 300, h: 5 }]));
        let font = x.open_font("cursor").unwrap();
        let cursor = x.create_glyph_cursor(font, 152).unwrap();
        x.sync().unwrap();
        let shaper = later(Box::new(move |x| {
            x.change_window_attributes(root, x11::CW_CURSOR, &[cursor]).unwrap();
            x.sync().unwrap();
        }));
        assert!(!c.next_frame(20_000).unwrap());
        shaper.join().unwrap();
        assert!(start.elapsed() < Duration::from_secs(10));

        // Whatever is drawn, moved or uncovered: the picture is the screen's, and what became
        // different is among the changes.
        let mut seed = 7u32;
        let mut rnd = |n: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (seed >> 16) % n
        };
        let gc = x.create_gc(root, 0).unwrap();
        for round in 0..60 {
            let before = c.pixels().to_vec();
            for _ in 0..1 + rnd(4) {
                let at = (rnd(800) as i16 - 50, rnd(600) as i16 - 50);
                let (w, h) = (1 + rnd(200) as u16, 1 + rnd(120) as u16);
                match rnd(4) {
                    0 => paint(&mut x, root, rnd(0x7fff) * 0x201, (at.0, at.1, w, h)),
                    1 => paint(&mut x, win, rnd(0x7fff) * 0x201, (at.0, at.1, w, h)),
                    2 => x.configure_window(win, x11::CONFIG_X | x11::CONFIG_Y, &[at.0 as u32, at.1 as u32]).unwrap(),
                    _ => {
                        let copy = Req::new(62, 0).u32(root).u32(root).u32(gc).i16(at.0).i16(at.1);
                        x.send(copy.i16(rnd(600) as i16).i16(rnd(400) as i16).u16(w).u16(h)).unwrap();
                    }
                }
            }
            x.sync().unwrap();
            while c.next_frame(30).unwrap() {}
            assert!(on_screen(&mut x, area) == c.pixels(), "round {round}");
            let changes = c.changes().expect("where it changed");
            let pixels = before.as_chunks::<4>().0.iter().zip(c.pixels().as_chunks::<4>().0);
            for (i, _) in pixels.enumerate().filter(|(_, (a, b))| a != b) {
                let (px, py) = (i % area.width as usize, i / area.width as usize);
                let known = |r: &Rect| (r.x..r.x + r.w).contains(&px) && (r.y..r.y + r.h).contains(&py);
                assert!(changes.iter().any(known), "round {round}: {px}, {py}");
            }
        }
        assert!(c.waits_for_changes());
    }

    #[test]
    #[ignore = "needs Xvfb; run on the Linux test host with --ignored"]
    fn reads_everything_from_a_server_that_does_not_report_everything() {
        let vd = VirtualDisplay::spawn(Some(87), 320, 300, None).unwrap();
        let t = vd.target();
        let area = Area { left: 0, top: 0, width: 320, height: 300 };
        let mut x = Conn::connect(&t).unwrap();
        let root = x.root();
        let mut c = Capturer::open_on(&t, area).unwrap();
        c.next_frame(0).unwrap();
        paint(&mut x, root, 0x112233, (0, 0, 10, 10));
        c.next_frame(50).unwrap();
        assert!(c.waits_for_changes());

        // The rows compared go round, and equal ones change nothing.
        let end = Instant::now() + Duration::from_secs(1);
        while Instant::now() < end {
            assert!(!c.next_frame(20).unwrap());
        }
        assert!(c.waits_for_changes());

        // The screen looks different from the picture, and the server said nothing.
        let (_, seg) = c.shm.as_mut().unwrap();
        seg.as_mut_slice()[290 * 320 * 4 + 1] ^= 0xff;
        let deadline = Instant::now() + Duration::from_secs(20);
        while c.waits_for_changes() {
            assert!(Instant::now() < deadline, "the difference went unnoticed");
            c.changes();
            c.next_frame(5).unwrap();
        }
        assert_eq!(c.changes(), None);
        assert!(on_screen(&mut x, area) == c.pixels());

        // From here on as without DAMAGE.
        paint(&mut x, root, 0x445566, (100, 200, 10, 10));
        assert!(c.next_frame(0).unwrap());
        assert!(on_screen(&mut x, area) == c.pixels());
        assert!(!c.waits_for_changes());
    }

    #[test]
    #[ignore = "needs Xvfb; run on the Linux test host with --ignored"]
    fn tracks_named_cursors() {
        let vd = VirtualDisplay::spawn(Some(74), 200, 200, None).unwrap();
        let t = vd.target();
        let tracker = CursorTracker::new_on(&t);
        assert_eq!(tracker.current(), Cursor::Arrow);

        // A window whose cursor is the cursor-font I-beam, named the way Xcursor names it.
        let mut c = Conn::connect(&t).unwrap();
        let xfixes = c.xfixes().unwrap().unwrap();
        let font = c.open_font("cursor").unwrap();
        let cursor = c.create_glyph_cursor(font, 152).unwrap();
        c.send(Req::new(xfixes.opcode, 23).u32(cursor).u16(5).pad(2).bytes(b"xterm")).unwrap();
        let root = c.root();
        let win = c.create_window(root, 100, 0, 100, 200, 1, x11::CW_CURSOR, &[cursor]).unwrap();
        c.map_window(win).unwrap();
        c.sync().unwrap();

        let mut inj = Injector::on(t.clone());
        inj.set_area(Area { left: 0, top: 0, width: 200, height: 200 });
        let wait_for = |want: Cursor| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while tracker.current() != want {
                assert!(Instant::now() < deadline, "cursor never became {want:?}");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        inj.handle(&crate::proto::ClientMsg::MouseMove { x: 150, y: 100 });
        wait_for(Cursor::IBeam);
        // Of those without a name, the ones that show nothing hide the cursor.
        let (own, blank) = (c.create_glyph_cursor(font, 88).unwrap(), c.create_blank_cursor(win).unwrap());
        for (cursor, want) in [(blank, Cursor::Hidden), (own, Cursor::Arrow), (blank, Cursor::Hidden), (cursor, Cursor::IBeam)] {
            c.change_window_attributes(win, x11::CW_CURSOR, &[cursor]).unwrap();
            c.sync().unwrap();
            wait_for(want);
        }
        inj.handle(&crate::proto::ClientMsg::MouseMove { x: 20, y: 100 });
        wait_for(Cursor::Arrow);
    }

    #[test]
    #[ignore = "needs Xvfb; prints capture timings"]
    fn capture_speed_full_hd() {
        let vd = VirtualDisplay::spawn(Some(75), 1920, 1080, None).unwrap();
        let area = Area { left: 0, top: 0, width: 1920, height: 1080 };
        let mut c = Capturer::open_on(&vd.target(), area).unwrap();
        for shm in [true, false] {
            if !shm {
                c.drop_shm();
            }
            let t0 = Instant::now();
            for _ in 0..20 {
                c.next_frame(0).unwrap();
            }
            eprintln!("{}: {:.1} ms per 1920x1080 frame", c.backend(), t0.elapsed().as_secs_f64() * 1000.0 / 20.0);
        }
    }

    #[test]
    fn changed_places_and_their_rows() {
        let area = Area { left: 100, top: 50, width: 200, height: 100 };
        let r = |left, top, width, height| Area { left, top, width, height };
        assert_eq!(within(r(0, 0, 1000, 1000), area), Some(Rect { x: 0, y: 0, w: 200, h: 100 }));
        assert_eq!(within(r(110, 60, 5, 6), area), Some(Rect { x: 10, y: 10, w: 5, h: 6 }));
        assert_eq!(within(r(-20, 140, 130, 50), area), Some(Rect { x: 0, y: 90, w: 10, h: 10 }));
        assert_eq!(within(r(0, 0, 100, 1000), area), None);
        assert_eq!(within(r(300, 60, 10, 10), area), None);
        assert_eq!(within(r(100, 150, 10, 10), area), None);

        let at = |y, h| Rect { x: 3, y, w: 1, h };
        assert_eq!(rows(&[]), vec![]);
        assert_eq!(rows(&[at(500, 10), at(0, 5)]), vec![0..5, 500..510]);
        // Close ones become one stretch, and one inside another does not end it early.
        assert_eq!(rows(&[at(0, 5), at(5 + ROW_GAP, 1)]), vec![0..6 + ROW_GAP]);
        assert_eq!(rows(&[at(0, 5), at(6 + ROW_GAP, 1)]), vec![0..5, 6 + ROW_GAP..7 + ROW_GAP]);
        assert_eq!(rows(&[at(0, 300), at(10, 5), at(310, 5)]), vec![0..315]);
    }

    #[test]
    fn clips_to_root() {
        let root = Area { left: 0, top: 0, width: 1920, height: 1080 };
        assert_eq!(clip(root, root), Some(root));
        let half = Area { left: 960, top: -10, width: 1920, height: 1080 };
        assert_eq!(clip(half, root), Some(Area { left: 960, top: 0, width: 960, height: 1070 }));
        assert_eq!(clip(Area { left: 1920, top: 0, width: 10, height: 10 }, root), None);
        let huge = Area { left: 0, top: 0, width: 70000, height: 10 };
        assert_eq!(clip(huge, Area { left: 0, top: 0, width: 70000, height: 10 }), None);
    }

    #[test]
    fn cursor_names() {
        assert_eq!(cursor_from_name("xterm"), Cursor::IBeam);
        assert_eq!(cursor_from_name("text"), Cursor::IBeam);
        assert_eq!(cursor_from_name("left_ptr"), Cursor::Arrow);
        assert_eq!(cursor_from_name("default"), Cursor::Arrow);
        assert_eq!(cursor_from_name("hand2"), Cursor::Hand);
        assert_eq!(cursor_from_name("pointer"), Cursor::Hand);
        assert_eq!(cursor_from_name("progress"), Cursor::AppStarting);
        assert_eq!(cursor_from_name("watch"), Cursor::Wait);
        assert_eq!(cursor_from_name("sb_h_double_arrow"), Cursor::SizeWe);
        assert_eq!(cursor_from_name("ns-resize"), Cursor::SizeNs);
        assert_eq!(cursor_from_name("nwse-resize"), Cursor::SizeNwse);
        assert_eq!(cursor_from_name("top_right_corner"), Cursor::SizeNesw);
        assert_eq!(cursor_from_name("not-allowed"), Cursor::No);
        assert_eq!(cursor_from_name("fleur"), Cursor::SizeAll);
        assert_eq!(cursor_from_name("question_arrow"), Cursor::Help);
        assert_eq!(cursor_from_name("crosshair"), Cursor::Cross);
        assert_eq!(cursor_from_name("something-odd"), Cursor::Arrow);
    }
}
