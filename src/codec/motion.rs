//! Moved content: scrolled pages and dragged windows.
//!
//! Most tiles such a change touches show pixels that were on the screen a moment ago, a little
//! further up, down or aside. `find` looks for the one shift that explains many of them, and the
//! encoder has the viewer copy those tiles (`ENC_COPY`) instead of sending them again.
//!
//! `find` only guesses, from a few short stretches of pixels (probes) taken from the tiles that
//! changed and looked up in the previous frame. Whether a tile really moved is decided by
//! comparing all of it (`Shift::moved`), so a wrong guess costs time, never pixels.

use super::Rect;
use std::collections::HashMap;

/// Pixels in a probe: part of one screen row, starting at the left edge of a tile.
const PROBE: usize = 64;
/// Probes looked up per frame.
const PROBES: usize = 12;
/// Colour changes along a probe that make it worth looking up; a flat one is found everywhere.
const MIN_EDGES: usize = 6;
/// Places one probe may be found at; more means a repeating pattern that says nothing.
const MAX_PLACES: usize = 24;
/// How far a window dragged diagonally is looked for, per axis and frame. Straight up, down and
/// to the side the whole screen is searched.
const DRAG: usize = 128;
/// Probes that have to agree on a shift.
const MIN_VOTES: usize = 2;
/// Tiles tried to tell the best of the shifts most probes agree on.
const SAMPLE: usize = 24;

/// How content moved: what a frame shows at (x, y), the frame before showed at (x + dx, y + dy).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Shift {
    pub dx: isize,
    pub dy: isize,
}

impl Shift {
    /// Top-left corner of the place `r` came from, if all of it is on the `w`x`h` screen.
    pub fn source(self, r: Rect, w: usize, h: usize) -> Option<(usize, usize)> {
        let (x, y) = (r.x.checked_add_signed(self.dx)?, r.y.checked_add_signed(self.dy)?);
        (x + r.w <= w && y + r.h <= h).then_some((x, y))
    }

    /// Whether `cur` shows in `r` exactly what `prev` showed at its source (BGRA, `w`x`h`).
    pub fn moved(self, prev: &[u8], cur: &[u8], w: usize, h: usize, r: Rect) -> bool {
        self.source(r, w, h).is_some_and(|(x, y)| (0..r.h).all(|i| row(prev, w, x, y + i, r.w) == row(cur, w, r.x, r.y + i, r.w)))
    }

    /// Sort key for copies of this shift: none then overwrites pixels a later one still reads
    /// (first those on the side the content came from).
    pub fn order(self, r: Rect) -> (isize, isize) {
        let from = |at: usize, d: isize| if d < 0 { -(at as isize) } else { at as isize };
        (from(r.y, self.dy), from(r.x, self.dx))
    }
}

/// `n` pixels from (`x`, `y`) on of a BGRA image `w` pixels wide.
fn row(px: &[u8], w: usize, x: usize, y: usize, n: usize) -> &[u8] {
    let o = (y * w + x) * 4;
    &px[o..o + n * 4]
}

fn edges(px: &[u8]) -> usize {
    px.as_chunks::<4>().0.windows(2).filter(|p| p[0] != p[1]).count()
}

/// Where to take probes from tiles spread over `changed`: rows that changed and have a pattern.
fn probes(prev: &[u8], cur: &[u8], w: usize, changed: &[Rect]) -> Vec<(usize, usize)> {
    let usable = |r: &Rect| {
        let mut rows = (0..r.h).step_by(5).map(|k| r.y + (r.h / 2 + k) % r.h);
        rows.find(|&y| {
            let p = row(cur, w, r.x, y, PROBE);
            p != row(prev, w, r.x, y, PROBE) && edges(p) >= MIN_EDGES
        })
        .map(|y| (r.x, y))
    };
    // From each stretch of the list the first tile, of a few, that has something to look for.
    (0..PROBES)
        .filter_map(|i| {
            let stretch = &changed[i * changed.len() / PROBES..(i + 1) * changed.len() / PROBES];
            stretch.iter().filter(|r| r.w >= PROBE).take(4).find_map(usable)
        })
        .collect()
}

/// Pixel offsets in `line` at which `probe` is found.
fn places<'a>(line: &'a [u8], probe: &'a [u8]) -> impl Iterator<Item = usize> + 'a {
    // Two neighbouring pixels that differ, compared first: they rule out nearly every place.
    let key = probe.as_chunks::<4>().0.windows(2).position(|p| p[0] != p[1]).unwrap_or(0) * 4;
    let n = (line.len() + 4).saturating_sub(probe.len()) / 4;
    (0..n).filter(move |i| {
        let at = &line[i * 4..i * 4 + probe.len()];
        at[key..key + 8] == probe[key..key + 8] && at == probe
    })
}

/// The shifts that explain where `look` finds at least `MIN_VOTES` of the `probes`, those that
/// explain the most of them first.
fn vote(probes: &[(usize, usize)], look: impl Fn(usize, usize, &mut Vec<Shift>)) -> Vec<Shift> {
    let mut votes: HashMap<Shift, usize> = HashMap::new();
    let mut found = Vec::new();
    for &(x, y) in probes {
        found.clear();
        look(x, y, &mut found);
        if found.len() <= MAX_PLACES {
            found.iter().for_each(|s| *votes.entry(*s).or_default() += 1);
        }
    }
    let mut votes: Vec<(Shift, usize)> = votes.into_iter().filter(|v| v.1 >= MIN_VOTES).collect();
    // Among equals the shortest way first (and always in the same order).
    votes.sort_by_key(|&(s, n)| (std::cmp::Reverse(n), s.dx.abs() + s.dy.abs(), s.dx, s.dy));
    votes.into_iter().map(|v| v.0).collect()
}

/// The shift that explains the most of the `changed` tiles of `cur`, compared with `prev` (both
/// BGRA, `w`x`h`), if any explains a good part of them. `drags`: look for diagonal ones too.
pub fn find(prev: &[u8], cur: &[u8], w: usize, h: usize, changed: &[Rect], drags: bool) -> Option<Shift> {
    let probes = probes(prev, cur, w, changed);
    if probes.len() < MIN_VOTES {
        return None;
    }
    let best = |shifts: Vec<Shift>| {
        let sample: Vec<Rect> = changed.iter().step_by(changed.len().div_ceil(SAMPLE)).copied().collect();
        let mut best = None;
        let mut most = sample.len().div_ceil(8);
        for s in shifts.into_iter().take(3) {
            let n = sample.iter().filter(|r| s.moved(prev, cur, w, h, **r)).count();
            if n > most || (n == most && best.is_none()) {
                (best, most) = (Some(s), n);
            }
        }
        best
    };
    let straight = vote(&probes, |x, y, found| {
        let p = row(cur, w, x, y, PROBE);
        found.extend((0..h).filter(|&v| v != y && row(prev, w, x, v, PROBE) == p).map(|v| Shift { dx: 0, dy: v as isize - y as isize }));
        found.extend(places(row(prev, w, 0, y, w), p).filter(|&u| u != x).map(|u| Shift { dx: u as isize - x as isize, dy: 0 }));
    });
    if let Some(s) = best(straight) {
        return Some(s);
    }
    if !drags {
        return None;
    }
    best(vote(&probes, |x, y, found| {
        let p = row(cur, w, x, y, PROBE);
        let (x0, x1) = (x.saturating_sub(DRAG), (x + PROBE + DRAG).min(w));
        for v in (y.saturating_sub(DRAG)..(y + DRAG + 1).min(h)).filter(|&v| v != y) {
            let line = row(prev, w, x0, v, x1 - x0);
            found.extend(places(line, p).map(|u| Shift { dx: (x0 + u) as isize - x as isize, dy: v as isize - y as isize }).filter(|s| s.dx != 0));
        }
    }))
}

#[cfg(test)]
pub mod tests {
    use super::super::{TILE, tile_differs};
    use super::*;

    /// A page of random "text" `w`x`h`: rows of coloured strokes of random lengths on white.
    pub fn page(w: usize, h: usize, seed: u32) -> Vec<u8> {
        let mut v = vec![255u8; w * h * 4];
        let mut s = seed;
        for y in (0..h).filter(|y| y % 20 < 12) {
            let mut x = 0;
            while x < w {
                s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                let (ink, gap) = ((s >> 28) as usize + 1, (s >> 24 & 7) as usize + 1);
                for px in v[(y * w + x) * 4..(y * w + (x + ink).min(w)) * 4].as_chunks_mut::<4>().0 {
                    px.copy_from_slice(&[(s >> 16) as u8 & 0x7f, 30, 30, 255]);
                }
                x += ink + gap;
            }
        }
        v
    }

    /// The `w`x`h` part of `page` (`pw` pixels wide) at (`x`, `y`).
    pub fn part(page: &[u8], pw: usize, x: usize, y: usize, w: usize, h: usize) -> Vec<u8> {
        (y..y + h).flat_map(|v| row(page, pw, x, v, w).iter().copied()).collect()
    }

    fn tiles(w: usize, h: usize) -> Vec<Rect> {
        let tile = |x: usize, y: usize| Rect { x, y, w: TILE.min(w - x), h: TILE.min(h - y) };
        (0..h).step_by(TILE).flat_map(|y| (0..w).step_by(TILE).map(move |x| tile(x, y))).collect()
    }

    fn changed(prev: &[u8], cur: &[u8], w: usize, h: usize) -> Vec<Rect> {
        tiles(w, h).into_iter().filter(|r| tile_differs(prev, cur, w, *r)).collect()
    }

    #[test]
    fn scrolls_and_drags_are_found() {
        let (pw, ph, w, h) = (1400, 1200, 800, 600);
        let text = page(pw, ph, 5);
        let at = |x: usize, y: usize| part(&text, pw, x, y, w, h);
        let prev = at(300, 300);
        for (dx, dy) in [(0isize, 1isize), (0, 37), (0, -120), (0, 280), (0, -299), (45, 0), (-250, 0), (3, 7), (-60, 110), (128, -128)] {
            let cur = at(300usize.strict_add_signed(dx), 300usize.strict_add_signed(dy));
            let s = find(&prev, &cur, w, h, &changed(&prev, &cur, w, h), true);
            assert_eq!(s, Some(Shift { dx, dy }), "{dx}, {dy}");
        }
        // Too far for a drag; diagonal while drags are not looked for; and a different page.
        let other = part(&page(pw, ph, 77), pw, 300, 300, w, h);
        for (cur, drags) in [(at(450, 450), true), (at(303, 307), false), (other, true)] {
            assert_eq!(find(&prev, &cur, w, h, &changed(&prev, &cur, w, h), drags), None);
        }
        assert_eq!(find(&prev, &prev, w, h, &[], true), None);
        // Tiles narrower than a probe, at the edge of the screen, are not looked up.
        let narrow = [Rect { x: 768, y: 0, w: 32, h: 64 }; 20];
        assert_eq!(find(&prev, &at(300, 337), w, h, &narrow, true), None);
    }

    #[test]
    fn flat_and_repeating_content_is_no_guide() {
        let (w, h) = (640, 640);
        let flat = |v: u8| vec![v; w * h * 4];
        assert_eq!(find(&flat(9), &flat(200), w, h, &tiles(w, h), true), None);
        // Stripes: every probe is found all over the place.
        let stripes = |shift: usize| -> Vec<u8> { (0..w * h).flat_map(|i| [if (i % w + shift) % 8 < 4 { 0 } else { 255 }; 4]).collect() };
        assert_eq!(find(&stripes(0), &stripes(4), w, h, &tiles(w, h), true), None);
    }

    #[test]
    fn sources_stay_on_the_screen() {
        let r = Rect { x: 64, y: 64, w: 64, h: 36 };
        let from = |dx, dy| Shift { dx, dy }.source(r, 128, 100);
        assert_eq!((from(-64, 0), from(-65, 0), from(1, 0)), (Some((0, 64)), None, None));
        assert_eq!((from(0, -64), from(0, -65), from(0, 1)), (Some((64, 0)), None, None));
        assert_eq!(from(-1, -1), Some((63, 63)));
    }

    #[test]
    fn copies_go_from_the_side_the_content_came_from() {
        let sorted = |dx, dy| {
            let mut v: Vec<Rect> = [(0, 0), (1, 0), (0, 1), (1, 1)].map(|(x, y)| Rect { x: x * TILE, y: y * TILE, w: TILE, h: TILE }).into();
            v.sort_by_key(|r| Shift { dx, dy }.order(*r));
            v.iter().map(|r| (r.x / TILE, r.y / TILE)).collect::<Vec<_>>()
        };
        assert_eq!(sorted(0, 5), [(0, 0), (1, 0), (0, 1), (1, 1)]);
        assert_eq!(sorted(0, -5), [(0, 1), (1, 1), (0, 0), (1, 0)]);
        assert_eq!(sorted(-5, 0), [(1, 0), (0, 0), (1, 1), (0, 1)]);
        assert_eq!(sorted(-5, -5), [(1, 1), (0, 1), (1, 0), (0, 0)]);
    }
}
