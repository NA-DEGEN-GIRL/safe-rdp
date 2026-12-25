//! Tile codec.
//!
//! The screen is split into 64x64 tiles; tiles that differ from the last frame sent are
//! grouped into horizontal runs. Tiles that only moved (a scrolled page, a dragged window) are
//! copied by the viewer from where it shows them already (`motion`), uniform ones are sent as a
//! single colour, and the others are predicted from the left neighbour (PNG "Sub" filter on
//! BGR) and compressed with XPRESS+Huffman (`lz`).
//!
//! Quality modes (`proto::QUALITY_*`): lossless sends every tile exactly. Balanced (the default)
//! and low classify each changed tile first: tiles with few distinct colours or that mostly
//! repeat their left neighbour (text, UI, flat areas) stay exact, busy tiles (photos, video) go
//! through the lossy coder in `lossy` at quality 80 or 50. The encoder remembers which tiles the
//! viewer only holds approximately, and `refine` re-sends them exactly once they have stayed
//! unchanged for 300 ms (balanced) or 1.5 s (low), so a still screen always converges to the
//! exact pixels. Change detection compares captured pixels, never decoded ones.
//!
//! Wire format (payload of an `S_TILES` message):
//! `frame:u32 | flags:u8 | width:u16 | height:u16 | count:u16 | rect*`
//! `rect = x:u16 | y:u16 | w:u16 | h:u16 | enc:u8 | len:u32 | data[len]`
//! `enc`: `ENC_SOLID` (`b g r`), `ENC_XPRESS` (compressed Sub-filtered BGR rows), `ENC_RAW`
//! (the same uncompressed), `ENC_LOSSY` (see `lossy`) or, to viewers that said they take it
//! (`proto::HELLO_COPY`), `ENC_COPY` (`x:u16 | y:u16`: the pixels the viewer shows there).
//! Rects are drawn in order, so a copy sees what the ones before it drew.

use crate::bail;
use crate::platform::mem::LockedBuf;
use crate::proto::{QUALITY_BALANCED, QUALITY_LOSSLESS, QUALITY_LOW, Rd};
use crate::util::Result;
use lz::{Compressor, Decompressor};
use motion::Shift;
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

pub mod lossy;
pub mod lz;
mod motion;

pub const TILE: usize = 64;
pub const ENC_SOLID: u8 = 0;
pub const ENC_XPRESS: u8 = 1;
pub const ENC_RAW: u8 = 2;
pub const ENC_LOSSY: u8 = 3;
pub const ENC_COPY: u8 = 4;
pub const FLAG_LAST: u8 = 1;
/// Split a frame into several messages once a message grows past this: the viewer decodes one
/// while the next is under way, and sound and replies get their turn in between.
pub const CHUNK_BYTES: usize = 256 << 10;

/// Tiles with at most this many distinct colours count as text/UI and stay exact.
const FEW_COLORS: usize = 48;
/// Lossy quality and refinement delay of the balanced and low modes.
const BALANCED: (u8, Duration) = (80, Duration::from_millis(300));
const LOW: (u8, Duration) = (50, Duration::from_millis(1500));
/// Busy runs are cut after this many tiles so the workers share the load evenly.
const LOSSY_RUN_TILES: usize = 8;
/// Refinement runs stay short so `refine` can keep close to its byte budget.
const REFINE_RUN_TILES: usize = 4;
/// Threads used at most, the calling one included.
const MAX_THREADS: usize = 8;
/// Coding fewer pixels than this is done on the calling thread.
const PARALLEL_PIXELS: usize = 128 * 1024;
/// The same for only comparing or copying them.
const PARALLEL_PLAIN: usize = 1 << 20;
/// Fewer changed tiles than this are not worth a search for moved content.
const MIN_MOVED: usize = 12;
/// Most frames that go by without a search for diagonal moves after such a search found nothing
/// (first one frame, then twice as many each time): a video changes much of every frame.
const MAX_PAUSE: u32 = 16;
/// Total rect area one `S_TILES` message may cover, in screens (see `Decoder::apply`).
const MAX_COVERAGE: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

impl Rect {
    /// The smallest rect holding both.
    pub fn union(self, o: Rect) -> Rect {
        let (x, y) = (self.x.min(o.x), self.y.min(o.y));
        let (right, bottom) = ((self.x + self.w).max(o.x + o.w), (self.y + self.h).max(o.y + o.h));
        Rect { x, y, w: right - x, h: bottom - y }
    }
}

pub struct EncodedRect {
    pub rect: Rect,
    pub enc: u8,
    pub data: Vec<u8>,
}

impl EncodedRect {
    pub fn wire_len(&self) -> usize {
        13 + self.data.len()
    }
}

struct Worker {
    comp: Compressor,
    filtered: Vec<u8>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        crate::util::wipe(&mut self.filtered);
    }
}

/// How a tile that changed is sent.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Solid([u8; 3]),
    /// Busy: approximately, at this quality.
    Lossy(u8),
    Exact,
}

/// One rectangle to encode.
#[derive(Clone, Copy)]
struct Job {
    rect: Rect,
    kind: Kind,
}

#[derive(Clone, Copy)]
struct TileState {
    /// The viewer holds a lossy approximation of this tile.
    lossy: bool,
    /// When the tile was last sent.
    sent: Instant,
}

pub struct Encoder {
    /// The captured pixels last sent for every tile (never the decoded lossy ones).
    prev: LockedBuf,
    width: usize,
    height: usize,
    force_full: bool,
    workers: Vec<Worker>,
    quality: u32,
    tiles: Vec<TileState>,
    lossy_tiles: usize,
    /// The viewer takes `ENC_COPY`.
    copies: bool,
    /// Searches for diagonal moves: how many frames are still to go by without one, and how
    /// many the latest pause took.
    pause: (u32, u32),
}

fn sub_filter(src: &[u8], stride: usize, r: Rect, out: &mut Vec<u8>) {
    out.clear();
    out.reserve(r.w * r.h * 3);
    for row in r.y..r.y + r.h {
        let line = &src[(row * stride + r.x) * 4..(row * stride + r.x + r.w) * 4];
        let (mut lb, mut lg, mut lr) = (0u8, 0u8, 0u8);
        for px in line.as_chunks::<4>().0 {
            out.push(px[0].wrapping_sub(lb));
            out.push(px[1].wrapping_sub(lg));
            out.push(px[2].wrapping_sub(lr));
            (lb, lg, lr) = (px[0], px[1], px[2]);
        }
    }
}

/// Undoes `sub_filter` into rectangle `r` of `fb` (`filtered` holds exactly `r.w * r.h * 3` bytes).
fn unfilter(filtered: &[u8], fb: &mut [u8], fbw: usize, r: Rect) {
    let mut src = filtered.as_chunks::<3>().0.iter();
    for row in r.y..r.y + r.h {
        let (mut lb, mut lg, mut lr) = (0u8, 0u8, 0u8);
        for (px, s) in fb[(row * fbw + r.x) * 4..(row * fbw + r.x + r.w) * 4].as_chunks_mut::<4>().0.iter_mut().zip(&mut src) {
            lb = lb.wrapping_add(s[0]);
            lg = lg.wrapping_add(s[1]);
            lr = lr.wrapping_add(s[2]);
            px.copy_from_slice(&[lb, lg, lr, 255]);
        }
    }
}

fn solid_color(src: &[u8], stride: usize, r: Rect) -> Option<[u8; 3]> {
    let o = (r.y * stride + r.x) * 4;
    let first = [src[o], src[o + 1], src[o + 2]];
    for row in r.y..r.y + r.h {
        let line = &src[(row * stride + r.x) * 4..(row * stride + r.x + r.w) * 4];
        if !line.as_chunks::<4>().0.iter().all(|p| p[..3] == first) {
            return None;
        }
    }
    Some(first)
}

fn tile_differs(a: &[u8], b: &[u8], stride: usize, r: Rect) -> bool {
    (r.y..r.y + r.h).any(|row| {
        let o = (row * stride + r.x) * 4;
        a[o..o + r.w * 4] != b[o..o + r.w * 4]
    })
}

/// Which tiles of the row of tiles covering pixel rows `ys` differ between `a` and `b` (BGRA,
/// `w` pixels wide).
fn differing(a: &[u8], b: &[u8], w: usize, ys: Range<usize>) -> Vec<bool> {
    let mut out = vec![false; w.div_ceil(TILE)];
    for y in ys {
        let (a, b) = (&a[y * w * 4..(y + 1) * w * 4], &b[y * w * 4..(y + 1) * w * 4]);
        // Mostly nothing changed, and whole rows compare fastest.
        if a != b {
            for ((a, b), d) in a.chunks(TILE * 4).zip(b.chunks(TILE * 4)).zip(&mut out) {
                *d = *d || a != b;
            }
        }
    }
    out
}

/// True for tiles worth sending lossy: more than `FEW_COLORS` distinct colours (unlike text and
/// UI) and at least half of the pixels differing from their left neighbour (unlike anti-aliased
/// text on flat backgrounds). Busy content stops the scan early.
fn is_busy(src: &[u8], stride: usize, r: Rect) -> bool {
    // Open-addressed set of the colours seen so far; the forced alpha byte keeps keys nonzero.
    let mut seen = [0u32; 128];
    let mut colors = 0;
    let (mut changes, limit) = (0, r.w * r.h / 2);
    for row in r.y..r.y + r.h {
        let line = &src[(row * stride + r.x) * 4..(row * stride + r.x + r.w) * 4];
        let mut left = 0;
        for px in line.as_chunks::<4>().0 {
            let c = u32::from_le_bytes([px[0], px[1], px[2], 1]);
            if c == left {
                continue;
            }
            left = c;
            changes += 1;
            if colors <= FEW_COLORS {
                let mut h = (c.wrapping_mul(0x9e37_79b1) >> 25) as usize;
                while seen[h] != c {
                    if seen[h] == 0 {
                        seen[h] = c;
                        colors += 1;
                        break;
                    }
                    h = (h + 1) & 127;
                }
            }
            if colors > FEW_COLORS && changes > limit {
                return true;
            }
        }
    }
    false
}

/// How to send tile `r`; `lossy`: the quality of busy ones, if they may be sent lossy.
fn classify(src: &[u8], stride: usize, r: Rect, lossy: Option<u8>) -> Kind {
    match (solid_color(src, stride, r), lossy) {
        (Some(c), _) => Kind::Solid(c),
        (None, Some(q)) if is_busy(src, stride, r) => Kind::Lossy(q),
        _ => Kind::Exact,
    }
}

fn encode_rect(w: &mut Worker, src: &[u8], stride: usize, Job { rect, kind }: Job) -> EncodedRect {
    let mut data = Vec::new();
    let enc = match kind {
        Kind::Solid(c) => {
            data.extend_from_slice(&c);
            ENC_SOLID
        }
        Kind::Lossy(q) => {
            lossy::encode(src, stride, rect, q, &mut data);
            ENC_LOSSY
        }
        Kind::Exact => {
            sub_filter(src, stride, rect, &mut w.filtered);
            if w.comp.compress(&w.filtered, &mut data) {
                ENC_XPRESS
            } else {
                data.clone_from(&w.filtered);
                ENC_RAW
            }
        }
    };
    EncodedRect { rect, enc, data }
}

/// Threads there are for coding tiles.
pub fn max_threads() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(1, MAX_THREADS)
}

/// How many of `workers` to use for `pixels` of work that is worth sharing from `least` on.
pub fn enough<W>(workers: &mut [W], pixels: usize, least: usize) -> &mut [W] {
    let n = if pixels < least { 1 } else { workers.len() };
    &mut workers[..n]
}

/// Runs `f(worker, i)` for every `i < n`, each worker on a thread of its own (the first on the
/// calling one); the results come back in index order.
fn parallel<W: Send, T: Send>(workers: &mut [W], n: usize, f: impl Fn(&mut W, usize) -> T + Sync) -> Vec<T> {
    let n_threads = workers.len().min(n).max(1);
    let (own, others) = workers[..n_threads].split_first_mut().expect("at least one worker");
    let next = AtomicUsize::new(0);
    let work = |wk: &mut W| {
        let mut mine = Vec::new();
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            if i >= n {
                return mine;
            }
            mine.push((i, f(wk, i)));
        }
    };
    let mut out: Vec<(usize, T)> = std::thread::scope(|s| {
        let work = &work;
        let handles: Vec<_> = others.iter_mut().map(|wk| s.spawn(move || work(wk))).collect();
        let mut out = work(own);
        out.extend(handles.into_iter().flat_map(|h| h.join().expect("codec thread panicked")));
        out
    });
    out.sort_unstable_by_key(|e| e.0);
    out.into_iter().map(|(_, v)| v).collect()
}

/// Runs `f(worker, band, top, rect, item)` for every one of `items`, whose rects each lie within
/// one row of tiles: `band` is that row of `fb` (BGRA, `w` pixels wide), which starts at pixel row
/// `top`. The rows are shared out among the workers (`parallel`), each row's items in order; the
/// results come back by row, in the order of the items.
pub fn by_rows<W: Send, T: Sync, R: Send>(
    workers: &mut [W],
    fb: &mut [u8],
    w: usize,
    items: &[(Rect, T)],
    f: impl Fn(&mut W, &mut [u8], usize, Rect, &T) -> R + Sync,
) -> Vec<R> {
    let mut rows: Vec<Vec<&(Rect, T)>> = (0..fb.len().div_ceil(w * TILE * 4)).map(|_| Vec::new()).collect();
    for item in items {
        rows[item.0.y / TILE].push(item);
    }
    let bands = fb.chunks_mut(w * TILE * 4).enumerate();
    let rows: Vec<_> = bands.zip(rows).filter(|r| !r.1.is_empty()).map(Mutex::new).collect();
    let done = parallel(workers, rows.len(), |wk, i| {
        let mut row = rows[i].lock().unwrap_or_else(PoisonError::into_inner);
        let ((i, band), items) = &mut *row;
        items.iter().map(|(r, item)| f(wk, band, *i * TILE, *r, item)).collect::<Vec<R>>()
    });
    done.into_iter().flatten().collect()
}

fn pixels(rects: &[Rect]) -> usize {
    rects.iter().map(|r| r.w * r.h).sum()
}

impl Encoder {
    pub fn new() -> Result<Encoder> {
        let workers = (0..max_threads())
            .map(|_| Ok(Worker { comp: Compressor::new()?, filtered: Vec::new() }))
            .collect::<Result<Vec<_>>>()?;
        Ok(Encoder {
            prev: LockedBuf::new(0),
            width: 0,
            height: 0,
            force_full: true,
            workers,
            quality: QUALITY_BALANCED,
            tiles: Vec::new(),
            lossy_tiles: 0,
            copies: false,
            pause: (0, 0),
        })
    }

    /// Selects lossless / balanced / low-bandwidth encoding (`proto::QUALITY_*`); other values
    /// are ignored (see `quality`). Tiles already sent lossy are refined under the new mode's
    /// delay, which is zero for lossless.
    pub fn set_quality(&mut self, quality: u32) {
        if matches!(quality, QUALITY_LOSSLESS | QUALITY_BALANCED | QUALITY_LOW) {
            self.quality = quality;
        }
    }

    /// Lets the encoder have the viewer copy what only moved: for one that takes `ENC_COPY`.
    pub fn allow_copies(&mut self) {
        self.copies = true;
    }

    /// The quality mode in effect (`proto::QUALITY_*`).
    #[cfg(test)]
    pub fn quality(&self) -> u32 {
        self.quality
    }

    /// Lossy quality (None: exact only) and refinement delay of the current mode.
    fn mode(&self) -> (Option<u8>, Duration) {
        match self.quality {
            QUALITY_BALANCED => (Some(BALANCED.0), BALANCED.1),
            QUALITY_LOW => (Some(LOW.0), LOW.1),
            _ => (None, Duration::ZERO),
        }
    }

    /// True while some regions were sent lossy and still await a lossless refinement.
    pub fn needs_refine(&self) -> bool {
        self.lossy_tiles > 0
    }

    /// Lossless re-sends of lossy regions that have stayed unchanged long enough, oldest first,
    /// limited to about `budget_bytes` on the wire (at least one run is sent, so refinement
    /// always progresses). Call with the current frame, right after `encode` or on its own when
    /// nothing changed; tiles that differ from the frame last encoded are left to the next `encode`.
    pub fn refine(&mut self, cur: &[u8], w: usize, h: usize, budget_bytes: usize) -> Vec<EncodedRect> {
        self.refine_at(cur, w, h, budget_bytes, Instant::now())
    }

    pub fn request_full(&mut self) {
        self.force_full = true;
    }

    fn tiles_x(&self) -> usize {
        self.width.div_ceil(TILE)
    }

    fn tile_rect(&self, t: usize) -> Rect {
        let (x, y) = (t % self.tiles_x() * TILE, t / self.tiles_x() * TILE);
        Rect { x, y, w: TILE.min(self.width - x), h: TILE.min(self.height - y) }
    }

    /// The tiles `r` (within the screen) touches.
    fn tiles_in(&self, r: Rect) -> impl Iterator<Item = usize> + use<> {
        let (across, columns) = (self.tiles_x(), r.x / TILE..(r.x + r.w).div_ceil(TILE));
        (r.y / TILE..(r.y + r.h).div_ceil(TILE)).flat_map(move |y| columns.clone().map(move |x| y * across + x))
    }

    fn mark(&mut self, t: usize, lossy: bool, now: Instant) {
        let s = &mut self.tiles[t];
        match (s.lossy, lossy) {
            (false, true) => self.lossy_tiles += 1,
            (true, false) => self.lossy_tiles -= 1,
            _ => {}
        }
        *s = TileState { lossy, sent: now };
    }

    fn encode_jobs(&mut self, cur: &[u8], w: usize, jobs: &[Job]) -> Vec<EncodedRect> {
        let work = jobs.iter().filter(|j| !matches!(j.kind, Kind::Solid(_))).map(|j| j.rect.w * j.rect.h).sum();
        parallel(enough(&mut self.workers, work, PARALLEL_PIXELS), jobs.len(), |wk, i| encode_rect(wk, cur, w, jobs[i]))
    }

    /// The tiles of `cur` that differ from the previous frame, in row-major order; `dirty` as for
    /// `encode_dirty`.
    fn changed_tiles(&mut self, cur: &[u8], dirty: Option<&[Rect]>) -> Vec<usize> {
        let (w, h, n) = (self.width, self.height, self.tiles.len());
        let mut look = vec![false; if dirty.is_some() { n } else { 0 }];
        for r in dirty.unwrap_or_default() {
            self.tiles_in(*r).for_each(|t| look[t] = true);
        }
        let look: Vec<(usize, Rect)> = (0..look.len()).filter(|&t| look[t]).map(|t| (t, self.tile_rect(t))).collect();
        let prev = self.prev.as_slice();
        // Where most of the screen has to be looked at, whole rows of it compare faster.
        if dirty.is_some() && look.len() * 2 < n {
            let workers = enough(&mut self.workers, look.len() * TILE * TILE, PARALLEL_PLAIN);
            let differs = parallel(workers, look.len(), |_, i| tile_differs(cur, prev, w, look[i].1));
            return look.iter().zip(differs).filter(|(_, d)| *d).map(|((t, _), _)| *t).collect();
        }
        let workers = enough(&mut self.workers, w * h, PARALLEL_PLAIN);
        let rows = parallel(workers, h.div_ceil(TILE), |_, i| differing(cur, prev, w, i * TILE..((i + 1) * TILE).min(h)));
        (0..n).zip(rows.into_iter().flatten()).filter(|(_, d)| *d).map(|(t, _)| t).collect()
    }

    /// Which of the changed tiles `rects` only moved, and how. Not worth it for a few tiles.
    fn moved(&mut self, cur: &[u8], rects: &[Rect]) -> Option<(Shift, Vec<bool>)> {
        if !self.copies || rects.len() < MIN_MOVED {
            return None;
        }
        let (prev, w, h) = (self.prev.as_slice(), self.width, self.height);
        let (left, pause) = self.pause;
        let shift = motion::find(prev, cur, w, h, rects, left == 0);
        self.pause = match (shift, left) {
            (Some(_), _) => (0, 0),
            (None, 0) => {
                let pause = (pause * 2).clamp(1, MAX_PAUSE);
                (pause, pause)
            }
            (None, _) => (left - 1, pause),
        };
        let shift = shift?;
        let workers = enough(&mut self.workers, pixels(rects), PARALLEL_PLAIN);
        Some((shift, parallel(workers, rects.len(), |_, i| shift.moved(prev, cur, w, h, rects[i]))))
    }

    /// Copies for the tiles `moved` by `shift` (row-major), in runs, in the order they are safe in
    /// (`Shift::order`). A copy of something the viewer holds only approximately is no better.
    fn copy_moved(&mut self, shift: Shift, moved: &[(usize, Rect)], now: Instant) -> Vec<EncodedRect> {
        let (w, h) = (self.width, self.height);
        let source = |r: Rect| shift.source(r, w, h).map(|(x, y)| Rect { x, y, ..r }).expect("a moved tile has a source");
        // Looked up before any tile is marked: the copies are of the frame before.
        let lossy: Vec<bool> = moved.iter().map(|&(_, r)| self.tiles_in(source(r)).any(|t| self.tiles[t].lossy)).collect();
        let mut runs: Vec<Rect> = Vec::new();
        let mut last = None;
        for (&(t, r), lossy) in moved.iter().zip(lossy) {
            self.mark(t, lossy, now);
            match runs.last_mut() {
                Some(run) if r.x != 0 && last == Some(t - 1) => run.w += r.w,
                _ => runs.push(r),
            }
            last = Some(t);
        }
        runs.sort_by_key(|r| shift.order(*r));
        let copy = |rect: Rect| {
            let s = source(rect);
            EncodedRect { rect, enc: ENC_COPY, data: [(s.x as u16).to_le_bytes(), (s.y as u16).to_le_bytes()].concat() }
        };
        runs.into_iter().map(copy).collect()
    }

    /// Encodes the regions of `cur` (BGRA, top-down, `w*h*4` bytes) that changed since the last
    /// call.
    pub fn encode(&mut self, cur: &[u8], w: usize, h: usize) -> Vec<EncodedRect> {
        self.encode_dirty(cur, w, h, None)
    }

    /// `encode` for a caller that knows where `cur` can differ from the frame of the last call:
    /// only within `dirty` (rects on the screen; `None`: anywhere).
    pub fn encode_dirty(&mut self, cur: &[u8], w: usize, h: usize, dirty: Option<&[Rect]>) -> Vec<EncodedRect> {
        self.encode_at(cur, w, h, dirty, Instant::now())
    }

    fn encode_at(&mut self, cur: &[u8], w: usize, h: usize, dirty: Option<&[Rect]>, now: Instant) -> Vec<EncodedRect> {
        assert_eq!(cur.len(), w * h * 4);
        if w != self.width || h != self.height {
            self.prev = LockedBuf::new(w * h * 4);
            self.width = w;
            self.height = h;
            self.force_full = true;
            self.tiles = vec![TileState { lossy: false, sent: now }; w.div_ceil(TILE) * h.div_ceil(TILE)];
            self.lossy_tiles = 0;
        }
        let full = std::mem::take(&mut self.force_full);
        let changed = if full { (0..self.tiles.len()).collect() } else { self.changed_tiles(cur, dirty) };
        if changed.is_empty() {
            return Vec::new();
        }
        let rects: Vec<Rect> = changed.iter().map(|&t| self.tile_rect(t)).collect();
        let (shift, moved) = match if full { None } else { self.moved(cur, &rects) } {
            Some((shift, moved)) => (Some(shift), moved),
            None => (None, vec![false; changed.len()]),
        };

        // Kept for comparison with the next frame, and classified unless they moved.
        let quality = self.mode().0;
        let tiles: Vec<(Rect, bool)> = rects.iter().copied().zip(moved).collect();
        let workers = enough(&mut self.workers, pixels(&rects), PARALLEL_PIXELS);
        let kinds = by_rows(workers, self.prev.as_mut_slice(), w, &tiles, |_, band, top, r, moved| {
            for y in r.y..r.y + r.h {
                let (from, to) = ((y * w + r.x) * 4, ((y - top) * w + r.x) * 4);
                band[to..to + r.w * 4].copy_from_slice(&cur[from..from + r.w * 4]);
            }
            (!moved).then(|| classify(cur, w, r, quality))
        });
        let tiles = || changed.iter().copied().zip(rects.iter().copied()).zip(kinds.iter().copied());

        let mut out = Vec::new();
        if let Some(shift) = shift {
            let moved: Vec<(usize, Rect)> = tiles().filter(|(_, kind)| kind.is_none()).map(|(tile, _)| tile).collect();
            out = self.copy_moved(shift, &moved, now);
        }
        // Horizontal runs of tiles sent the same way.
        let mut jobs: Vec<Job> = Vec::new();
        let (mut last, mut run_tiles) = (None, 0);
        for ((t, rect), kind) in tiles() {
            let Some(kind) = kind else { continue };
            let lossy = matches!(kind, Kind::Lossy(_));
            self.mark(t, lossy, now);
            let cap = if lossy { LOSSY_RUN_TILES } else { usize::MAX };
            match jobs.last_mut() {
                Some(j) if rect.x != 0 && last == Some(t - 1) && j.kind == kind && run_tiles < cap => {
                    j.rect.w += rect.w;
                    run_tiles += 1;
                }
                _ => {
                    jobs.push(Job { rect, kind });
                    run_tiles = 1;
                }
            }
            last = Some(t);
        }
        out.extend(self.encode_jobs(cur, w, &jobs));
        out
    }

    fn refine_at(&mut self, cur: &[u8], w: usize, h: usize, budget_bytes: usize, now: Instant) -> Vec<EncodedRect> {
        if self.lossy_tiles == 0 || w != self.width || h != self.height || cur.len() != w * h * 4 {
            return Vec::new();
        }
        let (_, settle) = self.mode();
        // Runs of settled lossy tiles sent together, as (send time, first tile, tile count).
        let mut runs: Vec<(Instant, usize, usize)> = Vec::new();
        for (t, s) in self.tiles.iter().enumerate() {
            if !s.lossy || now.saturating_duration_since(s.sent) < settle {
                continue;
            }
            match runs.last_mut() {
                Some((sent, first, n)) if *first + *n == t && t % self.tiles_x() != 0 && *sent == s.sent && *n < REFINE_RUN_TILES => {
                    *n += 1;
                }
                _ => runs.push((s.sent, t, 1)),
            }
        }
        runs.sort_by_key(|&(sent, first, _)| (sent, first));
        let rects: Vec<Rect> = runs.iter().map(|&(_, first, n)| self.tile_rect(first).union(self.tile_rect(first + n - 1))).collect();
        let mut jobs = rects.into_iter().map(|rect| Job { rect, kind: Kind::Exact });

        let (mut out, mut total) = (Vec::new(), 0);
        loop {
            // Compared as their turn comes: the budget covers only so many of them.
            let prev = self.prev.as_slice();
            let batch: Vec<Job> = jobs.by_ref().filter(|j| !tile_differs(cur, prev, w, j.rect)).take(self.workers.len()).collect();
            if batch.is_empty() {
                return out;
            }
            for (job, e) in batch.iter().zip(self.encode_jobs(cur, w, &batch)) {
                if !out.is_empty() && total + e.wire_len() > budget_bytes {
                    return out;
                }
                total += e.wire_len();
                for t in self.tiles_in(job.rect) {
                    self.mark(t, false, now);
                }
                out.push(e);
            }
        }
    }
}

/// Box-filters `src` (BGRA, `w*h`) down by `d` into `dst` (`(w/d)*(h/d)*4` bytes): all of it, or
/// only what `dirty` (rects of `src`) goes into. Returns the rects of `dst` it wrote.
pub fn downscale(src: &[u8], w: usize, h: usize, d: usize, dst: &mut [u8], dirty: Option<&[Rect]>) -> Vec<Rect> {
    let (dw, dh) = (w / d, h / d);
    assert_eq!(dst.len(), dw * dh * 4);
    let wanted: Vec<Rect> = match dirty {
        None => vec![Rect { x: 0, y: 0, w: dw, h: dh }],
        Some(rects) => rects
            .iter()
            .filter_map(|r| {
                let (x, y) = (r.x / d, r.y / d);
                let (right, bottom) = ((r.x + r.w).div_ceil(d).min(dw), (r.y + r.h).div_ceil(d).min(dh));
                (x < right && y < bottom).then(|| Rect { x, y, w: right - x, h: bottom - y })
            })
            .collect(),
    };
    // Cut at the rows of tiles, which are filled at the same time.
    let pieces: Vec<(Rect, ())> = wanted
        .iter()
        .flat_map(|r| {
            (r.y / TILE..(r.y + r.h).div_ceil(TILE)).map(move |i| {
                let (y, bottom) = (r.y.max(i * TILE), (r.y + r.h).min((i + 1) * TILE));
                (Rect { y, h: bottom - y, ..*r }, ())
            })
        })
        .collect();
    let n = (d * d) as u32;
    let mut threads = vec![(); max_threads()];
    let work = pixels(&wanted) * d * d;
    by_rows(enough(&mut threads, work, PARALLEL_PLAIN), dst, dw, &pieces, |_, band, top, r, _| {
        let mut acc = vec![[0u32; 3]; r.w];
        for y in r.y..r.y + r.h {
            acc.fill([0; 3]);
            for sy in y * d..y * d + d {
                let row = &src[(sy * w + r.x * d) * 4..(sy * w + (r.x + r.w) * d) * 4];
                for (a, block) in acc.iter_mut().zip(row.chunks_exact(d * 4)) {
                    for px in block.as_chunks::<4>().0 {
                        a[0] += px[0] as u32;
                        a[1] += px[1] as u32;
                        a[2] += px[2] as u32;
                    }
                }
            }
            let o = ((y - top) * dw + r.x) * 4;
            for (px, a) in band[o..o + r.w * 4].as_chunks_mut::<4>().0.iter_mut().zip(&acc) {
                px.copy_from_slice(&[((a[0] + n / 2) / n) as u8, ((a[1] + n / 2) / n) as u8, ((a[2] + n / 2) / n) as u8, 255]);
            }
        }
    });
    wanted
}

/// Packs encoded rects into one or more complete `S_TILES` messages (type byte included).
pub fn pack(frame: u32, width: usize, height: usize, rects: &[EncodedRect]) -> Vec<Vec<u8>> {
    let mut msgs = Vec::new();
    let mut i = 0;
    loop {
        let mut cur = Vec::with_capacity(64);
        cur.push(crate::proto::S_TILES);
        cur.extend_from_slice(&frame.to_le_bytes());
        cur.push(0);
        cur.extend_from_slice(&(width as u16).to_le_bytes());
        cur.extend_from_slice(&(height as u16).to_le_bytes());
        cur.extend_from_slice(&[0, 0]);
        let mut count = 0u16;
        while i < rects.len() && count < u16::MAX && (count == 0 || cur.len() + rects[i].wire_len() <= CHUNK_BYTES) {
            let e = &rects[i];
            for v in [e.rect.x, e.rect.y, e.rect.w, e.rect.h] {
                cur.extend_from_slice(&(v as u16).to_le_bytes());
            }
            cur.push(e.enc);
            cur.extend_from_slice(&(e.data.len() as u32).to_le_bytes());
            cur.extend_from_slice(&e.data);
            count += 1;
            i += 1;
        }
        cur[10..12].copy_from_slice(&count.to_le_bytes());
        let last = i >= rects.len();
        if last {
            cur[5] = FLAG_LAST;
        }
        msgs.push(cur);
        if last {
            return msgs;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TilesHeader {
    pub frame: u32,
    pub last: bool,
    pub width: usize,
    pub height: usize,
}

pub fn parse_header(payload: &[u8]) -> Result<TilesHeader> {
    let mut r = Rd(payload);
    let frame = r.u32()?;
    let flags = r.u8()?;
    let width = r.u16()? as usize;
    let height = r.u16()? as usize;
    if width == 0 || height == 0 {
        bail!("empty frame size");
    }
    Ok(TilesHeader { frame, last: flags & FLAG_LAST != 0, width, height })
}

/// What one decoding thread works with.
struct Scratch {
    decomp: Decompressor,
    filtered: Vec<u8>,
}

impl Drop for Scratch {
    fn drop(&mut self) {
        crate::util::wipe(&mut self.filtered);
    }
}

/// A rect's encoding and data as they arrived.
type Coded<'a> = (u8, &'a [u8]);

pub struct Decoder {
    workers: Vec<Scratch>,
    /// The rects the latest `apply` drew.
    rects: Vec<Rect>,
}

impl Decoder {
    pub fn new() -> Result<Decoder> {
        let workers = (0..max_threads())
            .map(|_| Ok(Scratch { decomp: Decompressor::new()?, filtered: Vec::new() }))
            .collect::<Result<Vec<_>>>()?;
        Ok(Decoder { workers, rects: Vec::new() })
    }

    /// The rects the latest successful `apply` drew, in order.
    pub fn rects(&self) -> &[Rect] {
        &self.rects
    }

    /// Applies the rects in `payload` to `fb` (BGRA, `fbw*fbh*4`); returns the dirty bounding box.
    ///
    /// The encoder never sends a pixel twice in one message, so rects covering more than
    /// `MAX_COVERAGE` times the screen are rejected: a few bytes per full-screen solid rect
    /// must not buy a host minutes of decoding.
    pub fn apply(&mut self, payload: &[u8], fb: &mut [u8], fbw: usize, fbh: usize) -> Result<Option<Rect>> {
        assert_eq!(fb.len(), fbw * fbh * 4);
        self.rects.clear();
        let mut r = Rd(payload);
        r.bytes(9)?;
        let count = r.u16()?;
        let mut tiles: Vec<(Rect, Coded)> = Vec::new();
        let mut area = 0;
        for _ in 0..count {
            let (x, y, w, h) = (r.u16()? as usize, r.u16()? as usize, r.u16()? as usize, r.u16()? as usize);
            let enc = r.u8()?;
            let len = r.u32()? as usize;
            let data = r.bytes(len)?;
            if w == 0 || h == 0 || x + w > fbw || y + h > fbh {
                bail!("tile out of bounds");
            }
            area += w * h;
            if area > MAX_COVERAGE * fbw * fbh {
                bail!("tiles cover the screen more than {MAX_COVERAGE} times");
            }
            tiles.push((Rect { x, y, w, h }, (enc, data)));
        }
        r.end()?;
        let mut rest = &tiles[..];
        while let Some(&(rect, (enc, data))) = rest.first() {
            let n = if enc == ENC_COPY {
                copy_rect(fb, fbw, fbh, rect, data)?;
                1
            } else {
                let n = rest.iter().position(|t| t.1.0 == ENC_COPY).unwrap_or(rest.len());
                self.draw(&rest[..n], fb, fbw)?;
                n
            };
            rest = &rest[n..];
        }
        self.rects.extend(tiles.iter().map(|t| t.0));
        Ok(self.rects.iter().copied().reduce(Rect::union))
    }

    /// Draws `tiles` (no copies) in order. The encoder's each lie within one row of tiles: many of
    /// them are drawn on several threads, a row at a time (`by_rows`).
    fn draw(&mut self, tiles: &[(Rect, Coded)], fb: &mut [u8], fbw: usize) -> Result<()> {
        let work = tiles.iter().filter(|t| t.1.0 != ENC_SOLID).map(|t| t.0.w * t.0.h).sum();
        let workers = enough(&mut self.workers, work, PARALLEL_PIXELS);
        if tiles.iter().all(|(r, _)| r.y / TILE == (r.y + r.h - 1) / TILE) {
            by_rows(workers, fb, fbw, tiles, |s, band, top, r, coded| draw_rect(s, band, fbw, top, r, coded)).into_iter().collect()
        } else {
            tiles.iter().try_for_each(|(r, coded)| draw_rect(&mut workers[0], fb, fbw, 0, *r, coded))
        }
    }
}

/// Draws an `ENC_COPY` rect: what `fb` shows at the place `data` names, which may overlap it.
fn copy_rect(fb: &mut [u8], fbw: usize, fbh: usize, r: Rect, data: &[u8]) -> Result<()> {
    let mut d = Rd(data);
    let (x, y) = (d.u16()? as usize, d.u16()? as usize);
    d.end()?;
    if x + r.w > fbw || y + r.h > fbh {
        bail!("copied tile out of bounds");
    }
    let mut copy_row = |i: usize| {
        let from = ((y + i) * fbw + x) * 4;
        fb.copy_within(from..from + r.w * 4, ((r.y + i) * fbw + r.x) * 4);
    };
    // No row is overwritten before it is copied.
    if y < r.y {
        (0..r.h).rev().for_each(&mut copy_row);
    } else {
        (0..r.h).for_each(&mut copy_row);
    }
    Ok(())
}

/// Draws a rect of any other encoding into `fb`: the screen from pixel row `top` on.
fn draw_rect(s: &mut Scratch, fb: &mut [u8], fbw: usize, top: usize, r: Rect, &(enc, data): &Coded) -> Result<()> {
    let r = Rect { y: r.y - top, ..r };
    match enc {
        ENC_SOLID => {
            let &[blue, green, red] = data else { bail!("bad solid tile") };
            for row in r.y..r.y + r.h {
                fb[(row * fbw + r.x) * 4..(row * fbw + r.x + r.w) * 4].as_chunks_mut::<4>().0.fill([blue, green, red, 255]);
            }
        }
        ENC_RAW => {
            if data.len() != r.w * r.h * 3 {
                bail!("bad raw tile");
            }
            unfilter(data, fb, fbw, r);
        }
        ENC_XPRESS => {
            s.filtered.resize(r.w * r.h * 3, 0);
            s.decomp.decompress(data, &mut s.filtered)?;
            unfilter(&s.filtered, fb, fbw, r);
        }
        ENC_LOSSY => lossy::decode(data, fb, fbw, r)?,
        _ => bail!("unknown tile encoding {enc}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lossy::tests::{photo, psnr};
    use motion::tests::{page, part};

    fn frame(w: usize, h: usize, seed: u32) -> Vec<u8> {
        let mut v = vec![0u8; w * h * 4];
        let mut s = seed;
        for (i, px) in v.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let (x, y) = (i % w, i / w);
            // Mix of flat areas, gradients and noise, like a real desktop.
            let c = if y < h / 3 {
                [40, 40, 40]
            } else if y < 2 * h / 3 {
                [(x % 256) as u8, (y % 256) as u8, 128]
            } else {
                s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                [(s >> 24) as u8, (s >> 16) as u8, (s >> 8) as u8]
            };
            px.copy_from_slice(&[c[0], c[1], c[2], 255]);
        }
        v
    }

    /// Text-like BGRA content: dark glyph strokes with a few anti-aliasing greys on white.
    fn text(w: usize, h: usize, seed: u32) -> Vec<u8> {
        let mut v = vec![255u8; w * h * 4];
        for (i, px) in v.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let (x, y) = (i % w, i / w);
            let (line, col) = (y % 16, x % 7);
            let glyph = (x / 7 * 31 + y / 16 * 17 + seed as usize) % 5;
            let ink = (2..12).contains(&line) && (col == glyph || (glyph == 0 && line == 6) || (glyph == 3 && line == 11));
            let edge = (2..12).contains(&line) && (col == glyph + 1);
            let g = if ink { 30 } else if edge { 140 + (line as u8 & 3) * 20 } else { 255 };
            px.copy_from_slice(&[g, g, g, 255]);
        }
        v
    }

    /// Copies a `w`x`h` BGRA image into `dst` (stride `dw`) at (`x`, `y`).
    fn blit(dst: &mut [u8], dw: usize, src: &[u8], w: usize, x: usize, y: usize) {
        for (row, line) in src.chunks_exact(w * 4).enumerate() {
            let o = ((y + row) * dw + x) * 4;
            dst[o..o + w * 4].copy_from_slice(line);
        }
    }

    fn apply(dec: &mut Decoder, fb: &mut [u8], w: usize, h: usize, id: u32, rects: &[EncodedRect]) {
        for m in pack(id, w, h, rects) {
            dec.apply(&m[1..], fb, w, h).unwrap();
        }
    }

    fn lossless() -> Encoder {
        let mut enc = Encoder::new().unwrap();
        enc.set_quality(QUALITY_LOSSLESS);
        enc
    }

    fn roundtrip(enc: &mut Encoder, dec: &mut Decoder, fb: &mut [u8], cur: &[u8], w: usize, h: usize, id: u32) -> usize {
        let rects = enc.encode(cur, w, h);
        let msgs = pack(id, w, h, &rects);
        for (i, m) in msgs.iter().enumerate() {
            let hdr = parse_header(&m[1..]).unwrap();
            assert_eq!((hdr.frame, hdr.width, hdr.height), (id, w, h));
            assert_eq!(hdr.last, i == msgs.len() - 1);
            dec.apply(&m[1..], fb, w, h).unwrap();
        }
        assert!(fb == cur, "decoded frame differs");
        rects.len()
    }

    #[test]
    fn lossless_roundtrip_and_diffs() {
        let (w, h) = (333, 250); // not a multiple of the tile size
        let mut enc = lossless();
        let mut dec = Decoder::new().unwrap();
        let mut fb = vec![0u8; w * h * 4];
        let f1 = frame(w, h, 1);
        assert!(roundtrip(&mut enc, &mut dec, &mut fb, &f1, w, h, 1) > 0);
        // Unchanged frame encodes to nothing.
        assert!(enc.encode(&f1, w, h).is_empty());
        // A single changed pixel produces exactly one tile.
        let mut f2 = f1.clone();
        f2[(200 * w + 300) * 4] ^= 0xff;
        let rects = enc.encode(&f2, w, h);
        assert_eq!(rects.len(), 1);
        assert_eq!(rects[0].rect, Rect { x: 256, y: 192, w: 64, h: 58 });
        let msgs = pack(2, w, h, &rects);
        dec.apply(&msgs[0][1..], &mut fb, w, h).unwrap();
        assert!(fb == f2);
        // Full refresh re-sends everything, as one run per tile row.
        enc.request_full();
        assert_eq!(roundtrip(&mut enc, &mut dec, &mut fb, &f2, w, h, 3), 4);
    }

    #[test]
    fn large_frame_is_chunked() {
        let (w, h) = (1920, 1080);
        let mut enc = lossless();
        let mut dec = Decoder::new().unwrap();
        let mut fb = vec![0u8; w * h * 4];
        let mut s = 7u32;
        let f: Vec<u8> = (0..w * h * 4)
            .map(|_| {
                s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                (s >> 24) as u8
            })
            .collect();
        let mut expect = f.clone();
        expect.as_chunks_mut::<4>().0.iter_mut().for_each(|p| p[3] = 255);
        let rects = enc.encode(&f, w, h);
        let msgs = pack(1, w, h, &rects);
        assert!(msgs.len() > 1, "incompressible frame should span several chunks");
        for m in &msgs {
            assert!(m.len() <= CHUNK_BYTES + w * TILE * 3 + 64);
            dec.apply(&m[1..], &mut fb, w, h).unwrap();
        }
        assert!(fb == expect);
    }

    #[test]
    fn downscale_box_filter() {
        // 5x2 -> 2x1 with d=2 (odd column dropped)
        let px = |v: u8| [v, v, v, 0];
        let src: Vec<u8> = [10, 20, 30, 40, 99, 30, 40, 50, 60, 99].iter().flat_map(|&v| px(v)).collect();
        let mut dst = vec![0u8; 2 * 4];
        downscale(&src, 5, 2, 2, &mut dst, None);
        assert_eq!(dst, [25, 25, 25, 255, 45, 45, 45, 255]);
    }

    #[test]
    fn decoder_rejects_bad_input() {
        let mut dec = Decoder::new().unwrap();
        let mut fb = vec![0u8; 16 * 16 * 4];
        let r = EncodedRect { rect: Rect { x: 10, y: 10, w: 10, h: 10 }, enc: ENC_SOLID, data: vec![1, 2, 3] };
        assert!(dec.apply(&pack(1, 16, 16, &[r])[0][1..], &mut fb, 16, 16).is_err());
        let r = EncodedRect { rect: Rect { x: 0, y: 0, w: 4, h: 4 }, enc: ENC_XPRESS, data: vec![9; 20] };
        assert!(dec.apply(&pack(1, 16, 16, &[r])[0][1..], &mut fb, 16, 16).is_err());
        let r = EncodedRect { rect: Rect { x: 0, y: 0, w: 4, h: 4 }, enc: ENC_RAW, data: vec![9; 47] };
        assert!(dec.apply(&pack(1, 16, 16, &[r])[0][1..], &mut fb, 16, 16).is_err());
        let r = EncodedRect { rect: Rect { x: 0, y: 0, w: 4, h: 4 }, enc: ENC_LOSSY, data: vec![80, 0] };
        assert!(dec.apply(&pack(1, 16, 16, &[r])[0][1..], &mut fb, 16, 16).is_err());
        let r = EncodedRect { rect: Rect { x: 0, y: 0, w: 4, h: 4 }, enc: 5, data: vec![] };
        assert!(dec.apply(&pack(1, 16, 16, &[r])[0][1..], &mut fb, 16, 16).is_err());
        assert!(dec.apply(&[0; 5], &mut fb, 16, 16).is_err());
    }

    /// Pixels covered by the rects of one packed message.
    fn coverage(msg: &[u8]) -> usize {
        let mut r = Rd(&msg[1..]);
        r.bytes(9).unwrap();
        let mut area = 0;
        for _ in 0..r.u16().unwrap() {
            let (_, _, w, h) = (r.u16().unwrap(), r.u16().unwrap(), r.u16().unwrap() as usize, r.u16().unwrap() as usize);
            r.u8().unwrap();
            let len = r.u32().unwrap() as usize;
            r.bytes(len).unwrap();
            area += w * h;
        }
        area
    }

    #[test]
    fn decoder_limits_work_per_message() {
        let (w, h) = (64, 32);
        let mut dec = Decoder::new().unwrap();
        let mut fb = vec![0u8; w * h * 4];
        let solid = |rect: Rect, c: u8| EncodedRect { rect, enc: ENC_SOLID, data: vec![c; 3] };
        let full = Rect { x: 0, y: 0, w, h };
        // Twice the screen is the limit; one more pixel is refused.
        assert!(dec.apply(&pack(1, w, h, &[solid(full, 1), solid(full, 2)])[0][1..], &mut fb, w, h).is_ok());
        let over = [solid(full, 3), solid(full, 4), solid(Rect { x: 5, y: 5, w: 1, h: 1 }, 5)];
        assert!(dec.apply(&pack(2, w, h, &over)[0][1..], &mut fb, w, h).is_err());
        // A hostile host packing thousands of full-screen solid rects into one message.
        let flood: Vec<EncodedRect> = (0..10_000).map(|i| solid(full, i as u8)).collect();
        let msgs = pack(3, w, h, &flood);
        assert_eq!(msgs.len(), 1);
        assert!(dec.apply(&msgs[0][1..], &mut fb, w, h).is_err());
    }

    #[test]
    fn encoder_messages_stay_within_the_decoder_limit() {
        // Every message the encoder produces (exact and lossy runs, refinement, chunked frames)
        // covers each pixel at most once.
        let check = |msgs: &[Vec<u8>], dec: &mut Decoder, fb: &mut [u8], w: usize, h: usize| {
            for m in msgs {
                assert!(coverage(m) <= w * h, "{} > {}", coverage(m), w * h);
                dec.apply(&m[1..], fb, w, h).unwrap();
            }
        };
        let mut dec = Decoder::new().unwrap();
        for quality in [QUALITY_BALANCED, QUALITY_LOW, QUALITY_LOSSLESS] {
            let (f, w, h) = mixed(5);
            let mut enc = Encoder::new().unwrap();
            enc.set_quality(quality);
            let mut fb = vec![0u8; w * h * 4];
            let t0 = Instant::now();
            check(&pack(1, w, h, &enc.encode_at(&f, w, h, None, t0)), &mut dec, &mut fb, w, h);
            enc.request_full();
            check(&pack(2, w, h, &enc.encode_at(&f, w, h, None, t0)), &mut dec, &mut fb, w, h);
            let refined = enc.refine_at(&f, w, h, usize::MAX, t0 + Duration::from_secs(5));
            assert_eq!(refined.is_empty(), quality == QUALITY_LOSSLESS);
            check(&pack(3, w, h, &refined), &mut dec, &mut fb, w, h);
            assert!(fb == f);
        }
        // An incompressible frame spread over several messages.
        let (w, h) = (1920, 1080);
        let mut s = 9u32;
        let f: Vec<u8> = (0..w * h * 4)
            .map(|_| {
                s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                (s >> 24) as u8
            })
            .collect();
        let mut enc = lossless();
        let mut fb = vec![0u8; w * h * 4];
        let msgs = pack(1, w, h, &enc.encode(&f, w, h));
        assert!(msgs.len() > 1);
        assert_eq!(msgs.iter().map(|m| coverage(m)).sum::<usize>(), w * h);
        check(&msgs, &mut dec, &mut fb, w, h);
    }

    #[test]
    fn classifier_separates_photos_from_text() {
        let full = Rect { x: 0, y: 0, w: 64, h: 64 };
        assert!(is_busy(&photo(64, 64, 1), 64, full));
        assert!(!is_busy(&text(64, 64, 1), 64, full));
        assert!(!is_busy(&vec![7u8; 64 * 64 * 4], 64, full));
        // Smooth anti-aliasing with many greys on a flat background still counts as text.
        let mut aa = vec![255u8; 64 * 64 * 4];
        for (i, px) in aa.as_chunks_mut::<4>().0.iter_mut().enumerate().filter(|(i, _)| i % 64 % 8 == 0) {
            let g = (i * 7 % 200) as u8;
            px.copy_from_slice(&[g, g, g.wrapping_add(1), 255]);
        }
        assert!(!is_busy(&aa, 64, full));
        // Random noise with only a few colours is text-like too (palette content).
        let mut s = 3u32;
        let pal: Vec<u8> = (0..64 * 64)
            .flat_map(|_| {
                s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                let c = (s >> 28) as u8 * 16;
                [c, c, c, 255]
            })
            .collect();
        assert!(!is_busy(&pal, 64, full));
        // Edge tiles of any size work.
        assert!(!is_busy(&photo(1, 1, 1), 1, Rect { x: 0, y: 0, w: 1, h: 1 }));
        assert!(is_busy(&photo(20, 64, 1), 20, Rect { x: 0, y: 0, w: 20, h: 64 }));
    }

    /// 256x128: photo-like tiles at x < 128, text-like tiles at x >= 128.
    fn mixed(seed: u32) -> (Vec<u8>, usize, usize) {
        let (w, h) = (256, 128);
        let mut f = text(w, h, seed);
        blit(&mut f, w, &photo(128, h, seed), 128, 0, 0);
        (f, w, h)
    }

    #[test]
    fn balanced_sends_busy_tiles_lossy_then_refines_to_exact() {
        let (f, w, h) = mixed(1);
        let mut enc = Encoder::new().unwrap();
        assert_eq!(enc.quality(), QUALITY_BALANCED);
        let mut dec = Decoder::new().unwrap();
        let mut fb = vec![0u8; w * h * 4];
        let t0 = Instant::now();
        let rects = enc.encode_at(&f, w, h, None, t0);
        assert!(rects.iter().any(|r| r.enc == ENC_LOSSY));
        for r in &rects {
            if r.rect.x < 128 {
                assert_eq!((r.enc, r.data[0]), (ENC_LOSSY, BALANCED.0), "busy {:?}", r.rect);
                assert!(r.rect.x + r.rect.w <= 128);
            } else {
                assert_ne!(r.enc, ENC_LOSSY, "text {:?}", r.rect);
            }
        }
        apply(&mut dec, &mut fb, w, h, 1, &rects);
        let text_area = Rect { x: 128, y: 0, w: 128, h };
        assert_eq!(psnr(&f, &fb, w, text_area), f64::INFINITY);
        assert!(psnr(&f, &fb, w, Rect { x: 0, y: 0, w: 128, h }) >= 34.0);
        assert!(enc.needs_refine());

        // Change detection compares captured pixels, so an unchanged screen sends nothing.
        assert!(enc.encode_at(&f, w, h, None, t0 + Duration::from_millis(100)).is_empty());
        // Nothing is refined before the region has settled for 300 ms.
        assert!(enc.refine_at(&f, w, h, usize::MAX, t0 + Duration::from_millis(299)).is_empty());
        let rects = enc.refine_at(&f, w, h, usize::MAX, t0 + Duration::from_millis(300));
        assert!(!rects.is_empty() && rects.iter().all(|r| r.enc != ENC_LOSSY && r.rect.x + r.rect.w <= 128));
        apply(&mut dec, &mut fb, w, h, 2, &rects);
        assert!(fb == f, "refined frame differs");
        assert!(!enc.needs_refine());
        assert!(enc.refine_at(&f, w, h, usize::MAX, t0 + Duration::from_secs(5)).is_empty());
        assert!(enc.encode_at(&f, w, h, None, t0 + Duration::from_secs(5)).is_empty());
    }

    #[test]
    fn changed_tiles_are_reclassified() {
        let (f, w, h) = mixed(2);
        let mut enc = Encoder::new().unwrap();
        let t0 = Instant::now();
        enc.encode_at(&f, w, h, None, t0);
        let lossy_before = enc.lossy_tiles;
        assert_eq!(lossy_before, 4);

        // A busy tile turns into text and a text tile into a photo.
        let mut g = f.clone();
        blit(&mut g, w, &text(64, 64, 9), 64, 0, 0);
        blit(&mut g, w, &photo(64, 64, 9), 64, 192, 64);
        let t1 = t0 + Duration::from_millis(200);
        let rects = enc.encode_at(&g, w, h, None, t1);
        let kinds: Vec<(usize, usize, bool)> = rects.iter().map(|r| (r.rect.x, r.rect.y, r.enc == ENC_LOSSY)).collect();
        assert_eq!(kinds, [(0, 0, false), (192, 64, true)]);
        assert_eq!(enc.lossy_tiles, lossy_before);

        // At t0 + 300 ms only the three tiles sent at t0 have settled; the new one waits.
        let rects = enc.refine_at(&g, w, h, usize::MAX, t0 + Duration::from_millis(300));
        let area: usize = rects.iter().map(|r| r.rect.w * r.rect.h).sum();
        assert_eq!(area, 3 * TILE * TILE);
        assert!(enc.needs_refine());
        // A frame that changed since the last encode is not refined from stale state.
        let mut moved = g.clone();
        moved[(70 * w + 200) * 4] ^= 0x40;
        assert!(enc.refine_at(&moved, w, h, usize::MAX, t1 + Duration::from_secs(1)).is_empty());
        assert_eq!(enc.refine_at(&g, w, h, usize::MAX, t1 + Duration::from_millis(300)).len(), 1);
        assert!(!enc.needs_refine());
    }

    #[test]
    fn refinement_respects_budget_oldest_first() {
        let (w, h) = (640, 384);
        let f = photo(w, h, 4);
        let mut enc = Encoder::new().unwrap();
        let mut dec = Decoder::new().unwrap();
        let mut fb = vec![0u8; w * h * 4];
        let t0 = Instant::now();
        let rects = enc.encode_at(&f, w, h, None, t0);
        assert!(rects.iter().all(|r| r.enc == ENC_LOSSY));
        apply(&mut dec, &mut fb, w, h, 1, &rects);
        assert_eq!(enc.lossy_tiles, 60);

        // The bottom-right tile changes later; it must be refined last.
        let mut g = f.clone();
        blit(&mut g, w, &photo(64, 64, 77), 64, 576, 320);
        let rects = enc.encode_at(&g, w, h, None, t0 + Duration::from_millis(100));
        apply(&mut dec, &mut fb, w, h, 2, &rects);

        let budget = 40_000;
        let now = t0 + Duration::from_secs(2);
        let mut calls = 0;
        let mut last_rect = None;
        loop {
            let rects = enc.refine_at(&g, w, h, budget, now);
            if rects.is_empty() {
                break;
            }
            let total: usize = rects.iter().map(EncodedRect::wire_len).sum();
            assert!(total <= budget || rects.len() == 1, "{total} bytes in {} rects", rects.len());
            last_rect = rects.last().map(|r| r.rect);
            apply(&mut dec, &mut fb, w, h, 3 + calls, &rects);
            calls += 1;
            assert!(calls < 100);
        }
        assert!(calls > 1, "budget should spread refinement over several calls");
        assert_eq!(last_rect, Some(Rect { x: 576, y: 320, w: 64, h: 64 }));
        assert!(fb == g, "refined frame differs");
        assert!(!enc.needs_refine());

        // A zero budget still makes progress, one run per call.
        enc.request_full();
        enc.encode_at(&g, w, h, None, now);
        let rects = enc.refine_at(&g, w, h, 0, now + Duration::from_secs(1));
        assert_eq!(rects.len(), 1);
        assert!(rects[0].rect.w <= REFINE_RUN_TILES * TILE);
    }

    #[test]
    fn low_mode_uses_lower_quality_and_waits_longer() {
        let (f, w, h) = mixed(3);
        let mut enc = Encoder::new().unwrap();
        enc.set_quality(QUALITY_LOW);
        assert_eq!(enc.quality(), QUALITY_LOW);
        let t0 = Instant::now();
        let rects = enc.encode_at(&f, w, h, None, t0);
        let lossy: Vec<_> = rects.iter().filter(|r| r.enc == ENC_LOSSY).collect();
        assert!(!lossy.is_empty() && lossy.iter().all(|r| r.data[0] == LOW.0));
        assert!(enc.refine_at(&f, w, h, usize::MAX, t0 + Duration::from_millis(300)).is_empty());
        assert!(enc.refine_at(&f, w, h, usize::MAX, t0 + Duration::from_millis(1499)).is_empty());
        assert!(!enc.refine_at(&f, w, h, usize::MAX, t0 + Duration::from_millis(1500)).is_empty());
        assert!(!enc.needs_refine());

        // Low quality spends fewer bytes on the same busy content than balanced.
        let bytes = |q: u32| {
            let mut e = Encoder::new().unwrap();
            e.set_quality(q);
            e.encode(&f, w, h).iter().filter(|r| r.enc == ENC_LOSSY).map(|r| r.data.len()).sum::<usize>()
        };
        assert!(bytes(QUALITY_LOW) < bytes(QUALITY_BALANCED));
    }

    #[test]
    fn lossless_mode_never_sends_lossy() {
        let (w, h) = (640, 384);
        let f = photo(w, h, 5);
        let mut enc = lossless();
        let mut dec = Decoder::new().unwrap();
        let mut fb = vec![0u8; w * h * 4];
        let rects = enc.encode(&f, w, h);
        assert!(rects.iter().all(|r| r.enc != ENC_LOSSY));
        assert_eq!(rects.len(), 6); // one run per tile row, as before quality modes existed
        apply(&mut dec, &mut fb, w, h, 1, &rects);
        assert!(fb == f);
        assert!(!enc.needs_refine());
        enc.set_quality(99); // unknown values are ignored
        assert_eq!(enc.quality(), QUALITY_LOSSLESS);

        // Switching to lossless refines what was sent lossy without waiting.
        let mut enc = Encoder::new().unwrap();
        let t0 = Instant::now();
        apply(&mut dec, &mut fb, w, h, 2, &enc.encode_at(&f, w, h, None, t0));
        assert!(enc.needs_refine());
        enc.set_quality(QUALITY_LOSSLESS);
        let rects = enc.refine_at(&f, w, h, usize::MAX, t0);
        assert!(rects.iter().all(|r| r.enc != ENC_LOSSY));
        apply(&mut dec, &mut fb, w, h, 3, &rects);
        assert!(fb == f && !enc.needs_refine());
        // A size change drops all refinement state.
        let mut enc = Encoder::new().unwrap();
        enc.encode_at(&f, w, h, None, t0);
        let small = photo(64, 64, 1);
        enc.encode_at(&small, 64, 64, None, t0);
        assert_eq!(enc.lossy_tiles, 1);
        assert!(enc.refine_at(&f, w, h, usize::MAX, t0 + Duration::from_secs(9)).is_empty());
    }

    /// The bytes of `rects`, and how many of them are copies.
    fn cost(rects: &[EncodedRect]) -> (usize, usize) {
        (rects.iter().map(EncodedRect::wire_len).sum(), rects.iter().filter(|r| r.enc == ENC_COPY).count())
    }

    #[test]
    fn what_only_moved_is_copied() {
        let (pw, ph, w, h) = (1400, 1400, 1000, 700);
        let doc = page(pw, ph, 3);
        // Scrolled by whole tiles and by odd amounts, further than a tile too, and dragged.
        for (dx, dy) in [(0isize, 1isize), (0, 64), (0, -120), (0, 333), (0, -299), (45, 0), (-64, 0), (7, 9), (-60, 110), (100, -70)] {
            let at = |x: usize, y: usize| part(&doc, pw, x, y, w, h);
            let (from, to) = (at(200, 300), at(200usize.strict_add_signed(dx), 300usize.strict_add_signed(dy)));
            let mut dec = Decoder::new().unwrap();
            let mut fb = vec![0u8; w * h * 4];
            let mut sizes = Vec::new();
            for copies in [false, true] {
                let mut enc = lossless();
                if copies {
                    enc.allow_copies();
                }
                let first = enc.encode(&from, w, h);
                assert_eq!(cost(&first).1, 0);
                apply(&mut dec, &mut fb, w, h, 1, &first);
                assert!(fb == from);
                let rects = enc.encode(&to, w, h);
                apply(&mut dec, &mut fb, w, h, 2, &rects);
                assert!(fb == to, "{dx}, {dy}");
                sizes.push(cost(&rects));
                // What was sent is what the next frame is compared with.
                assert!(enc.encode(&to, w, h).is_empty());
            }
            assert!(sizes[0].1 == 0 && sizes[1].1 > 0, "{dx}, {dy}: {sizes:?}");
            assert!(sizes[1].0 * 5 < sizes[0].0 * 4, "{dx}, {dy}: {sizes:?}");
        }
    }

    #[test]
    fn copies_stay_right_over_many_frames() {
        // A window with a scrolling page, dragged about over another page: every frame copies
        // from what earlier copies drew.
        let (w, h) = (900, 640);
        let (desk, doc) = (page(w, h, 11), page(500, 2000, 12));
        let mut enc = lossless();
        enc.allow_copies();
        let mut dec = Decoder::new().unwrap();
        let mut fb = vec![0u8; w * h * 4];
        let mut copies = 0;
        for i in 0..40 {
            let mut cur = desk.clone();
            let (x, y) = (40 + (i * 23) % 300, 30 + (i * 11) % 120);
            blit(&mut cur, w, &part(&doc, 500, 0, if i < 20 { 0 } else { i * 31 }, 500, 450), 500, x, y);
            let rects = enc.encode(&cur, w, h);
            copies += cost(&rects).1;
            apply(&mut dec, &mut fb, w, h, i as u32, &rects);
            assert!(fb == cur, "frame {i}");
        }
        assert!(copies > 100, "{copies}");
    }

    /// Whatever happens on the screen, and however closely the capturer says where: the viewer
    /// ends up with the host's picture.
    #[test]
    fn random_changes_come_out_right() {
        let (w, h) = (500, 390);
        let (doc, pic) = (page(w, 1200, 21), photo(w, h, 3));
        let mut seed = 5u64;
        let mut random = |below: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize % below
        };
        let mut copies = 0;
        for start in [QUALITY_LOSSLESS, QUALITY_BALANCED, QUALITY_LOW] {
            let mut enc = Encoder::new().unwrap();
            enc.set_quality(start);
            enc.allow_copies();
            let mut dec = Decoder::new().unwrap();
            let (mut cur, mut fb) = (doc[..w * h * 4].to_vec(), vec![0u8; w * h * 4]);
            let mut now = Instant::now();
            for step in 0..100 {
                let mut dirty = Vec::new();
                for _ in 0..random(4) {
                    let (rw, rh) = (1 + random(w), 1 + random(h));
                    let (x, y) = (random(w - rw + 1), random(h - rh + 1));
                    let from = match random(5) {
                        // Moved from elsewhere, drawn anew (text, a photo), or of one colour.
                        0 | 1 => part(&cur, w, random(w - rw + 1), random(h - rh + 1), rw, rh),
                        2 => part(&doc, w, x, random(1200 - rh + 1), rw, rh),
                        3 => part(&pic, w, x, y, rw, rh),
                        _ => [random(256) as u8, 90, 20, 255].repeat(rw * rh),
                    };
                    blit(&mut cur, w, &from, rw, x, y);
                    dirty.push(Rect { x, y, w: rw, h: rh });
                }
                match random(30) {
                    0 => enc.request_full(),
                    1 if start != QUALITY_LOSSLESS => enc.set_quality([QUALITY_BALANCED, QUALITY_LOW][random(2)]),
                    _ => (),
                }
                let hint = (random(6) > 0).then_some(&dirty[..]);
                let rects = enc.encode_at(&cur, w, h, hint, now);
                copies += cost(&rects).1;
                apply(&mut dec, &mut fb, w, h, step, &rects);
                now += Duration::from_millis(30);
                if random(3) == 0 {
                    apply(&mut dec, &mut fb, w, h, step, &enc.refine_at(&cur, w, h, 1 << random(18), now));
                }
                if step % 9 == 8 {
                    now += Duration::from_secs(9);
                    apply(&mut dec, &mut fb, w, h, step, &enc.refine_at(&cur, w, h, usize::MAX, now));
                    assert!(!enc.needs_refine(), "quality {start}, step {step}");
                }
                assert!(fb == cur || enc.needs_refine(), "quality {start}, step {step}");
            }
        }
        assert!(copies > 30, "{copies}");
    }

    #[test]
    fn a_copy_of_something_approximate_is_refined_too() {
        // A photo among text, sent approximately; then the page scrolls before it was refined.
        let (w, h) = (704, 640);
        let mut doc = page(w, 1000, 9);
        blit(&mut doc, w, &photo(384, 256, 1), 384, 128, 320);
        let at = |y: usize| part(&doc, w, 0, y, w, h);
        let mut enc = Encoder::new().unwrap();
        enc.allow_copies();
        let mut dec = Decoder::new().unwrap();
        let mut fb = vec![0u8; w * h * 4];
        let t0 = Instant::now();
        let first = enc.encode_at(&at(100), w, h, None, t0);
        assert!(first.iter().any(|r| r.enc == ENC_LOSSY));
        apply(&mut dec, &mut fb, w, h, 1, &first);
        let lossy = enc.lossy_tiles;
        let cur = at(190);
        let rects = enc.encode_at(&cur, w, h, None, t0 + Duration::from_millis(100));
        assert!(cost(&rects).1 > 0);
        apply(&mut dec, &mut fb, w, h, 2, &rects);
        // The photo came along as approximate as it was, and the host knows.
        assert!(fb != cur && psnr(&fb, &cur, w, Rect { x: 0, y: 0, w, h }) > 30.0);
        assert!(enc.lossy_tiles >= lossy, "{} of {lossy}", enc.lossy_tiles);
        assert!(enc.refine_at(&cur, w, h, usize::MAX, t0 + Duration::from_millis(350)).is_empty());
        let refined = enc.refine_at(&cur, w, h, usize::MAX, t0 + Duration::from_millis(450));
        assert!(!refined.is_empty() && !enc.needs_refine());
        apply(&mut dec, &mut fb, w, h, 3, &refined);
        assert!(fb == cur);
    }

    #[test]
    fn a_search_that_finds_nothing_is_not_repeated_every_frame() {
        let (w, h) = (640, 640);
        let mut enc = lossless();
        enc.allow_copies();
        enc.encode(&page(w, h, 1), w, h);
        let mut pauses = Vec::new();
        for i in 2..40 {
            enc.encode(&page(w, h, i), w, h);
            pauses.push(enc.pause);
        }
        assert_eq!(pauses[..6], [(1, 1), (0, 1), (2, 2), (1, 2), (0, 2), (4, 4)]);
        assert!(pauses.iter().all(|p| p.1 <= MAX_PAUSE) && pauses.last().unwrap().1 == MAX_PAUSE);
        // Straight ones are always looked for; finding one ends the pause.
        let doc = page(w, 2 * h, 50);
        enc.encode(&part(&doc, w, 0, 0, w, h), w, h);
        assert!(cost(&enc.encode(&part(&doc, w, 0, 90, w, h), w, h)).1 > 0);
        assert_eq!(enc.pause, (0, 0));
    }

    #[test]
    fn hints_say_where_to_look() {
        let (w, h) = (1000, 700);
        let old = page(w, h, 1);
        let mut cur = old.clone();
        for (x, y) in [(10, 10), (700, 300), (999, 699)] {
            cur[(y * w + x) * 4] ^= 0x55;
        }
        let at = |x: usize, y: usize| Rect { x, y, w: 1, h: 1 };
        let tiles = |rects: &[EncodedRect]| rects.iter().map(|r| (r.rect.x / TILE, r.rect.y / TILE)).collect::<Vec<_>>();
        let encode = |dirty: Option<&[Rect]>| {
            let mut enc = lossless();
            enc.encode(&old, w, h);
            let first = tiles(&enc.encode_dirty(&cur, w, h, dirty));
            (first, tiles(&enc.encode(&cur, w, h)))
        };
        let all = vec![(0, 0), (10, 4), (15, 10)];
        assert_eq!(encode(None), (all.clone(), vec![]));
        assert_eq!(encode(Some(&[at(999, 699), at(10, 10), at(700, 300), at(500, 500)])), (all.clone(), vec![]));
        // Rects may span tiles, overlap and cover the whole screen.
        let wide = Rect { x: 5, y: 5, w: 990, h: 20 };
        assert_eq!(encode(Some(&[wide, Rect { x: 0, y: 0, w, h }])), (all.clone(), vec![]));
        // What was not looked at is found by the next call that looks there.
        assert_eq!(encode(Some(&[wide])), (vec![(0, 0)], vec![(10, 4), (15, 10)]));
        assert_eq!(encode(Some(&[])), (vec![], all));
        // A new size and a full request look everywhere.
        let area = |rects: &[EncodedRect]| rects.iter().map(|r| r.rect.w * r.rect.h).sum::<usize>();
        let mut enc = lossless();
        assert_eq!(area(&enc.encode_dirty(&old, w, h, Some(&[]))), w * h);
        enc.request_full();
        assert_eq!(area(&enc.encode_dirty(&old, w, h, Some(&[]))), w * h);
    }

    #[test]
    fn copies_may_overlap_themselves() {
        let (w, h) = (40, 30);
        let old: Vec<u8> = (0..w * h).flat_map(|i| [i as u8, (i >> 8) as u8, 7, 255]).collect();
        let mut dec = Decoder::new().unwrap();
        for (from, to) in [((3, 4), (5, 9)), ((5, 9), (3, 4)), ((3, 4), (8, 4)), ((8, 4), (3, 4)), ((0, 0), (0, 0)), ((8, 2), (1, 7))] {
            let rect = Rect { x: to.0, y: to.1, w: 30, h: 20 };
            let data = [(from.0 as u16).to_le_bytes(), (from.1 as u16).to_le_bytes()].concat();
            let msg = pack(1, w, h, &[EncodedRect { rect, enc: ENC_COPY, data }]);
            let mut fb = old.clone();
            assert_eq!(dec.apply(&msg[0][1..], &mut fb, w, h).unwrap(), Some(rect));
            let mut want = old.clone();
            blit(&mut want, w, &part(&old, w, from.0, from.1, 30, 20), 30, to.0, to.1);
            assert!(fb == want, "{from:?} to {to:?}");
        }
    }

    #[test]
    fn bad_copies_are_refused() {
        let (w, h) = (100, 80);
        let mut dec = Decoder::new().unwrap();
        let mut fb = vec![9u8; w * h * 4];
        let rect = Rect { x: 10, y: 10, w: 64, h: 64 };
        for data in [vec![], vec![0; 3], vec![0; 5], vec![37, 0, 0, 0], vec![0, 0, 17, 0], vec![255; 4]] {
            let msg = pack(1, w, h, &[EncodedRect { rect, enc: ENC_COPY, data }]);
            assert!(dec.apply(&msg[0][1..], &mut fb, w, h).is_err());
        }
        assert!(fb.iter().all(|b| *b == 9));
        let msg = pack(1, w, h, &[EncodedRect { rect, enc: ENC_COPY, data: vec![36, 0, 16, 0] }]);
        assert!(dec.apply(&msg[0][1..], &mut fb, w, h).is_ok());
    }

    #[test]
    fn rects_of_any_shape_are_drawn_in_order() {
        // Not what the encoder sends (each of its rects is within a row of tiles), but valid;
        // later rects cover earlier ones, on one thread as on several.
        let (w, h) = (900, 500);
        let old = page(w, h, 4);
        let raw = |x: usize, y: usize, rw: usize, rh: usize| {
            let rect = Rect { x, y, w: rw, h: rh };
            let mut data = Vec::new();
            sub_filter(&old, w, rect, &mut data);
            EncodedRect { rect, enc: ENC_RAW, data }
        };
        let solid = |x: usize, y: usize, w: usize, h: usize, c: u8| EncodedRect { rect: Rect { x, y, w, h }, enc: ENC_SOLID, data: vec![c; 3] };
        let shapes = [
            vec![solid(0, 0, w, h, 1), raw(0, 0, w, 300), solid(20, 20, 300, 300, 2), raw(100, 100, 30, 30)],
            (0..h).step_by(TILE).flat_map(|y| [solid(0, y, w, TILE.min(h - y), 3), raw(5, y, w - 5, TILE.min(h - y))]).collect(),
        ];
        for rects in shapes {
            let mut dec = Decoder::new().unwrap();
            let (mut fb, mut want) = (vec![0u8; w * h * 4], vec![0u8; w * h * 4]);
            let msgs = pack(1, w, h, &rects);
            let mut drawn = Vec::new();
            for m in &msgs {
                dec.apply(&m[1..], &mut fb, w, h).unwrap();
                drawn.extend_from_slice(dec.rects());
            }
            for r in &rects {
                for y in r.rect.y..r.rect.y + r.rect.h {
                    let span = (y * w + r.rect.x) * 4..(y * w + r.rect.x + r.rect.w) * 4;
                    if r.enc == ENC_RAW {
                        want[span.clone()].copy_from_slice(&old[span]);
                    } else {
                        want[span].as_chunks_mut::<4>().0.fill([r.data[0], r.data[0], r.data[0], 255]);
                    }
                }
            }
            assert!(fb == want);
            assert_eq!(drawn, rects.iter().map(|r| r.rect).collect::<Vec<_>>());
        }
    }

    #[test]
    fn downscaling_what_changed_gives_the_same_picture() {
        let (w, h) = (1003, 707);
        let old = page(w, h, 6);
        let dirty = [Rect { x: 101, y: 63, w: 77, h: 140 }, Rect { x: 700, y: 500, w: 303, h: 207 }, Rect { x: 1002, y: 0, w: 1, h: 1 }];
        let new = page(w, h, 7);
        let mut cur = old.clone();
        for r in dirty {
            blit(&mut cur, w, &part(&new, w, r.x, r.y, r.w, r.h), r.w, r.x, r.y);
        }
        for d in [2, 3, 4] {
            let (dw, dh) = (w / d, h / d);
            let mut whole = vec![0u8; dw * dh * 4];
            assert_eq!(downscale(&cur, w, h, d, &mut whole, None), [Rect { x: 0, y: 0, w: dw, h: dh }]);
            let mut some = vec![0u8; dw * dh * 4];
            downscale(&old, w, h, d, &mut some, None);
            let before = some.clone();
            let wrote = downscale(&cur, w, h, d, &mut some, Some(&dirty));
            assert!(some == whole, "{d}");
            // It says where: nothing else is different from before.
            let inside = |x: usize, y: usize| wrote.iter().any(|r| (r.x..r.x + r.w).contains(&x) && (r.y..r.y + r.h).contains(&y));
            assert!((0..dw * dh).all(|i| inside(i % dw, i / dw) || some[i * 4..i * 4 + 4] == before[i * 4..i * 4 + 4]), "{d}");
            assert!(downscale(&cur, w, h, d, &mut some, Some(&[])).is_empty());
        }
    }

    #[test]
    #[ignore]
    fn timing_1080p_photo() {
        let (w, h) = (1920, 1080);
        let f = photo(w, h, 21);
        let mut dec = Decoder::new().unwrap();
        let mut fb = vec![0u8; w * h * 4];
        for (name, q) in [("balanced", QUALITY_BALANCED), ("low", QUALITY_LOW), ("lossless", QUALITY_LOSSLESS)] {
            let mut enc = Encoder::new().unwrap();
            enc.set_quality(q);
            let mut best = f64::MAX;
            let mut rects = Vec::new();
            for _ in 0..5 {
                enc.request_full();
                let t = Instant::now();
                rects = enc.encode(&f, w, h);
                best = best.min(t.elapsed().as_secs_f64() * 1000.0);
            }
            let msgs = pack(1, w, h, &rects);
            let bytes: usize = msgs.iter().map(Vec::len).sum();
            let mut dec_ms = f64::MAX;
            for _ in 0..5 {
                let t = Instant::now();
                for m in &msgs {
                    dec.apply(&m[1..], &mut fb, w, h).unwrap();
                }
                dec_ms = dec_ms.min(t.elapsed().as_secs_f64() * 1000.0);
            }
            let db = psnr(&f, &fb, w, Rect { x: 0, y: 0, w, h });
            println!(
                "{name:8}: encode {best:.1} ms ({} threads), decode {dec_ms:.1} ms, {:.0} KiB, {db:.1} dB",
                enc.workers.len(),
                bytes as f64 / 1024.0
            );
        }
    }
}
