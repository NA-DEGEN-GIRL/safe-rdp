//! Brings the remote picture to the size it has in the window.
//!
//! Every pixel shown is the average of the part of the picture it covers, each pixel of that
//! part counting as far as it is covered. So a picture made smaller keeps its strokes of text
//! equally strong wherever they fall, and one made larger repeats its pixels, mixing two only
//! where their border falls inside a pixel shown.

use crate::codec::{Rect, TILE, by_rows, enough, max_threads};
use std::ops::Range;

/// What the weights of the pixels covered along one side add up to. A colour times that fits
/// 16 bits, so that the compiler can work on eight of them at once.
const ONE: usize = 256;
/// Pixels, of the picture or shown, from which the work is shared among threads.
const PARALLEL_PIXELS: usize = 256 * 1024;
/// Threads used at most. More of them scale faster still, but the picture then lies about in the
/// caches of so many cores that the thread drawing the next frame loses as much time.
const THREADS: usize = 4;

/// The pixels of the picture that pixels shown cover, along one side.
struct Cover {
    /// For each pixel shown, the first pixel of the picture that is counted.
    first: Vec<usize>,
    /// The weights of that pixel for each pixel shown, then those of the one after it, and so
    /// on as far as any pixel shown reaches (0: not covered).
    weights: Vec<Vec<u16>>,
}

impl Cover {
    /// For the pixels `shown` of `d` that show `s`.
    fn new(s: usize, d: usize, shown: Range<usize>) -> Cover {
        // Measured so that a pixel of the picture is `d` long and one shown is `s`.
        let covers = |i: usize| i * s / d..((i + 1) * s).div_ceil(d);
        let most = shown.clone().map(|i| covers(i).len()).max().unwrap_or(0);
        let mut c = Cover { first: Vec::with_capacity(shown.len()), weights: vec![vec![0; shown.len()]; most] };
        for (n, i) in shown.enumerate() {
            let first = covers(i).start.min(s - most);
            c.first.push(first);
            let mut given = 0;
            for j in covers(i) {
                let upto = (((j + 1) * d).min((i + 1) * s) - i * s) * ONE;
                let due = (upto + s / 2) / s;
                c.weights[j - first][n] = (due - given) as u16;
                given = due;
            }
        }
        c
    }

    /// All pixels counted for any of the pixels shown.
    fn all(&self) -> Range<usize> {
        self.first[0]..self.first[self.first.len() - 1] + self.weights.len()
    }
}

/// Which of the `d` pixels shown the pixels `changed` of the picture's `s` have a part in.
pub fn shows(changed: Range<usize>, s: usize, d: usize) -> Range<usize> {
    changed.start * d / s..(changed.end * d).div_ceil(s)
}

/// A thread's memory for one row shown.
#[derive(Default)]
struct Row {
    /// The rows of the picture it covers, weighted and added up.
    sums: Vec<[u16; 4]>,
    /// For each pixel shown the one of `sums` to count next, and what those counted come to.
    next: Vec<[u16; 4]>,
    mixed: Vec<[u16; 4]>,
}

impl Drop for Row {
    fn drop(&mut self) {
        // It is of the remote screen.
        for px in [&mut self.sums, &mut self.next, &mut self.mixed].into_iter().flatten() {
            unsafe { std::ptr::write_volatile(px, [0; 4]) };
        }
    }
}

impl Row {
    /// Makes room for `covered` pixels of the picture and `shown` pixels.
    fn fit(&mut self, covered: usize, shown: usize) {
        if self.sums.len() < covered || self.next.len() < shown {
            let room = |n| vec![[0; 4]; n];
            *self = Row { sums: room(covered), next: room(shown), mixed: room(shown) };
        }
    }

    /// Adds up the rows of `src` (`stride` bytes each, from the first one that counts) with their
    /// `weights`.
    fn add_up(&mut self, src: &[u8], stride: usize, covered: usize, weights: impl Iterator<Item = u16>) {
        let sums = self.sums[..covered].as_flattened_mut();
        for (i, w) in weights.enumerate().filter(|&(i, w)| i == 0 || w != 0) {
            let row = src[i * stride..].iter().zip(&mut *sums);
            if i == 0 {
                row.for_each(|(&p, s)| *s = p as u16 * w);
            } else {
                row.for_each(|(&p, s)| *s += p as u16 * w);
            }
        }
    }

    /// Adds up the pixels of `sums` for each of `out`, which `first` and `weights` tell (as in
    /// `Cover`, but `first` counted from the first pixel of `sums`, and the weights `ONE` times
    /// as much, for each colour).
    fn mix(&mut self, first: &[usize], weights: &[Vec<u16>], out: &mut [u8]) {
        let (next, mixed) = (&mut self.next[..first.len()], self.mixed[..first.len()].as_flattened_mut());
        for (i, weights) in weights.iter().enumerate() {
            let sums = &self.sums[i..];
            for (next, &first) in next.iter_mut().zip(first) {
                *next = sums[first];
            }
            let part = |(&s, &w): (&u16, &u16)| ((s as u32 * w as u32) >> 16) as u16;
            let parts = next.as_flattened().iter().zip(weights).map(part).zip(&mut *mixed);
            if i == 0 {
                parts.for_each(|(p, m)| *m = p);
            } else {
                parts.for_each(|(p, m)| *m += p);
            }
        }
        for (out, &m) in out.iter_mut().zip(&*mixed) {
            *out = ((m as usize + ONE / 2) / ONE) as u8;
        }
    }
}

pub struct Scaler {
    workers: Vec<Row>,
}

impl Scaler {
    pub fn new() -> Scaler {
        Scaler { workers: (0..max_threads().min(THREADS)).map(|_| Row::default()).collect() }
    }

    /// Draws the pixels `[x0, x1)` by `[y0, y1)` of `dst` (`dw`x`dh`) as they show `src`
    /// (`sw`x`sh`, both BGRA).
    pub fn scale(
        &mut self,
        src: &[u8],
        (sw, sh): (usize, usize),
        dst: &mut [u8],
        (dw, dh): (usize, usize),
        (x0, y0, x1, y1): (usize, usize, usize, usize),
    ) {
        if sw == 0 || sh == 0 || x0 >= x1 || y0 >= y1 || x1 > dw || y1 > dh {
            return;
        }
        let bands: Vec<(Rect, ())> = (y0 / TILE..y1.div_ceil(TILE))
            .map(|t| (t * TILE).max(y0)..((t + 1) * TILE).min(y1))
            .map(|y| (Rect { x: x0, y: y.start, w: x1 - x0, h: y.len() }, ()))
            .collect();
        let shown = (x1 - x0) * (y1 - y0);
        if (sw, sh) == (dw, dh) {
            by_rows(enough(&mut self.workers, shown, PARALLEL_PIXELS), dst, dw, &bands, |_, band, top, r, _| {
                for y in r.y..r.y + r.h {
                    let row = ((y - top) * dw + r.x) * 4;
                    band[row..row + r.w * 4].copy_from_slice(&src[(y * sw + r.x) * 4..][..r.w * 4]);
                }
            });
            return;
        }
        let (across, down) = (Cover::new(sw, dw, x0..x1), Cover::new(sh, dh, y0..y1));
        let cols = across.all();
        let first: Vec<usize> = across.first.iter().map(|f| f - cols.start).collect();
        let by_colour = |w: &Vec<u16>| w.iter().flat_map(|&w| [(w as usize * ONE).min(u16::MAX as usize) as u16; 4]).collect();
        let weights: Vec<Vec<u16>> = across.weights.iter().map(by_colour).collect();
        let workers = enough(&mut self.workers, shown.max(cols.len() * down.all().len()), PARALLEL_PIXELS);
        by_rows(workers, dst, dw, &bands, |row, band, top, r, _| {
            row.fit(cols.len(), r.w);
            for y in r.y..r.y + r.h {
                let covered = &src[(down.first[y - y0] * sw + cols.start) * 4..];
                row.add_up(covered, sw * 4, cols.len(), down.weights.iter().map(|w| w[y - y0]));
                let at = ((y - top) * dw + r.x) * 4;
                row.mix(&first, &weights, &mut band[at..at + r.w * 4]);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The whole picture with what `f` gives for each pixel, scaled.
    fn scaled((sw, sh): (usize, usize), (dw, dh): (usize, usize), f: impl Fn(usize, usize) -> [u8; 3]) -> Vec<[u8; 4]> {
        let mut dst = vec![0u8; dw * dh * 4];
        Scaler::new().scale(&picture((sw, sh), f), (sw, sh), &mut dst, (dw, dh), (0, 0, dw, dh));
        dst.as_chunks::<4>().0.to_vec()
    }

    fn picture((w, h): (usize, usize), f: impl Fn(usize, usize) -> [u8; 3]) -> Vec<u8> {
        (0..w * h).flat_map(|i| f(i % w, i / w).into_iter().chain([255])).collect()
    }

    /// Something without a pattern.
    fn noise(x: usize, y: usize) -> [u8; 3] {
        let v = ((x as u32).wrapping_mul(73_856_093) ^ (y as u32).wrapping_mul(19_349_663)).wrapping_mul(2_654_435_761);
        [(v >> 24) as u8, (v >> 16) as u8, (v >> 8) as u8]
    }

    #[test]
    fn each_pixel_shown_is_the_average_of_what_it_covers() {
        // Half the size: blocks of four.
        let shown = scaled((4, 2), (2, 1), |x, y| if x < 2 { [4 * (x + y == 0) as u8, 100, 200] } else { [10, 20, 30] });
        assert_eq!(shown, [[1, 100, 200, 255], [10, 20, 30, 255]]);
        // Two thirds: one and a half pixels each.
        let shown = scaled((3, 1), (2, 1), |x, _| [[90, 0, 0], [30, 60, 0], [0, 0, 240]][x]);
        assert_eq!(shown, [[70, 20, 0, 255], [10, 20, 160, 255]]);
        // Larger: repeated, and mixed only where a border falls within a pixel.
        let two = |x: usize, _| [[1, 2, 3], [101, 202, 103]][x];
        assert_eq!(scaled((2, 1), (4, 1), two), [[1, 2, 3, 255], [1, 2, 3, 255], [101, 202, 103, 255], [101, 202, 103, 255]]);
        assert_eq!(scaled((2, 1), (3, 1), two), [[1, 2, 3, 255], [51, 102, 53, 255], [101, 202, 103, 255]]);
        // The same size.
        assert!(scaled((70, 130), (70, 130), noise).iter().enumerate().all(|(i, p)| p[..3] == noise(i % 70, i / 70)));

        // Against the average as it is defined.
        for ((sw, sh), (dw, dh)) in [((50, 40), (37, 11)), ((37, 11), (50, 40)), ((64, 3), (5, 3))] {
            let shown = scaled((sw, sh), (dw, dh), noise);
            for (i, got) in shown.iter().enumerate() {
                let (x, y) = (i % dw, i / dw);
                // How much of pixel `j` of `s` pixel `i` of `d` covers.
                let part = |i: usize, j: usize, s: usize, d: usize| {
                    ((j + 1) * d).min((i + 1) * s).saturating_sub((j * d).max(i * s)) as f64
                };
                let mut sum = [0.0; 3];
                for (sx, sy) in (0..sw * sh).map(|j| (j % sw, j / sw)) {
                    let area = part(x, sx, sw, dw) * part(y, sy, sh, dh) / (sw * sh) as f64;
                    sum.iter_mut().zip(noise(sx, sy)).for_each(|(s, c)| *s += area * c as f64);
                }
                for (got, want) in got.iter().zip(sum) {
                    assert!((*got as f64 - want).abs() < 1.6, "{sw}x{sh} to {dw}x{dh}, {x}, {y}: {got} for {want}");
                }
            }
        }
    }

    #[test]
    fn weights_cover_everything_once() {
        for (s, d) in [(3840, 1920), (3840, 1728), (1920, 1919), (1919, 1920), (7680, 160), (1, 500), (500, 1), (1366, 999)] {
            let c = Cover::new(s, d, 0..d);
            let mut next = 0;
            for i in 0..d {
                let weights: Vec<usize> = c.weights.iter().map(|w| w[i] as usize).collect();
                assert_eq!(weights.iter().sum::<usize>(), ONE);
                // Each goes on where the last one ended, or in the pixel it ended in.
                let from = c.first[i] + weights.iter().position(|&w| w != 0).unwrap();
                assert!(from <= next, "{s} to {d}: {i} starts at {from}, the one before ended at {next}");
                next = c.first[i] + weights.iter().rposition(|&w| w != 0).unwrap() + 1;
            }
            assert_eq!((c.all(), next), (0..s, s));
        }
    }

    #[test]
    fn one_colour_stays_that_colour() {
        for (from, to) in [((640, 480), (360, 270)), ((100, 100), (333, 250)), ((1000, 30), (37, 29)), ((64, 64), (63, 65))] {
            for c in [[0, 0, 0], [255, 255, 255], [1, 128, 254]] {
                assert!(scaled(from, to, |_, _| c).iter().all(|p| p[..3] == c && p[3] == 255), "{from:?} to {to:?}");
            }
        }
    }

    #[test]
    fn a_part_is_drawn_as_in_the_whole() {
        let mut scaler = Scaler::new();
        for (from, (dw, dh)) in [((300, 200), (211, 141)), ((300, 200), (450, 300)), ((90, 150), (90, 150)), ((1200, 900), (800, 600))] {
            let whole = scaled(from, (dw, dh), noise);
            let src = picture(from, noise);
            for part in [(dw / 3, dh / 4, dw / 3 * 2, dh / 5 * 4), (dw - 1, dh - 1, dw, dh), (0, 70, 5, 71)] {
                let mut dst = vec![0u8; dw * dh * 4];
                scaler.scale(&src, from, &mut dst, (dw, dh), part);
                for (i, p) in dst.as_chunks::<4>().0.iter().enumerate() {
                    let inside = (part.0..part.2).contains(&(i % dw)) && (part.1..part.3).contains(&(i / dw));
                    assert_eq!(*p, if inside { whole[i] } else { [0; 4] }, "{part:?} of {dw}x{dh}: {i}");
                }
            }
            // Nonsense is ignored.
            let mut dst = vec![0u8; dw * dh * 4];
            for odd in [(0, 0, dw + 1, 1), (0, 0, 1, dh + 1), (3, 0, 2, 1), (0, 5, 1, 5)] {
                scaler.scale(&src, from, &mut dst, (dw, dh), odd);
            }
            assert!(dst.iter().all(|&b| b == 0));
        }
    }

    #[test]
    fn what_shows_a_change() {
        assert_eq!(shows(0..10, 100, 100), 0..10);
        assert_eq!(shows(1..2, 100, 50), 0..1);
        assert_eq!(shows(2..5, 100, 50), 1..3);
        assert_eq!(shows(1..2, 2, 3), 1..3);
        // Another colour of one pixel changes nothing beyond it.
        let (s, line) = (97, |i: usize| move |x: usize, _: usize| [255 * (x == i) as u8; 3]);
        for d in [40, 96, 97, 98, 300] {
            let before = scaled((s, 1), (d, 1), |_, _| [0; 3]);
            for i in 0..s {
                let after = scaled((s, 1), (d, 1), line(i));
                let shows = shows(i..i + 1, s, d);
                assert!((0..d).all(|x| before[x] == after[x] || shows.contains(&x)), "{i} of {s} on {d}");
            }
        }
    }
}
