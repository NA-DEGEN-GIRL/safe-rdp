//! Where the remote screen is drawn on the phone's: fitted to the surface, then zoomed in around
//! a point and moved about. Coordinates are surface pixels and remote pixels; the remote screen
//! is drawn at `scale()` surface pixels per remote pixel. A keyboard may cover the bottom of the
//! surface (`inset`): the picture keeps its size, and is placed and moved within the part left
//! visible.
//!
//! What was zoomed to is kept as it was asked for, and fitted to the surface when it is drawn: a
//! phone folded, unfolded or turned shows text at the size it had, and turned back the same as
//! before.

/// How far in one can zoom: this many surface pixels per remote pixel at most (but always at
/// least twice the fitted size).
const MAX_PIXEL_SCALE: f32 = 4.0;

#[derive(Clone, Debug, PartialEq)]
pub struct View {
    /// Surface size.
    pub sw: f32,
    pub sh: f32,
    /// Remote screen size.
    pub rw: f32,
    pub rh: f32,
    /// Surface pixels covered at the bottom (a keyboard).
    inset: f32,
    /// Surface pixels per remote pixel as zoomed to; 0: the whole remote screen, however large
    /// the surface. `scale` is what this surface allows of it.
    zoomed: f32,
    /// The remote point wanted at the centre of the visible part of the surface. `centre` is what
    /// the edges of the screen allow of it.
    cx: f32,
    cy: f32,
}

impl View {
    pub fn new(sw: f32, sh: f32, rw: f32, rh: f32) -> View {
        let mut v = View { sw: sw.max(1.0), sh: sh.max(1.0), rw: rw.max(1.0), rh: rh.max(1.0), inset: 0.0, zoomed: 0.0, cx: 0.0, cy: 0.0 };
        v.reset();
        v
    }

    /// Back to the whole screen, fitted.
    pub fn reset(&mut self) {
        self.zoomed = 0.0;
        (self.cx, self.cy) = (self.rw / 2.0, self.rh / 2.0);
    }

    /// 1 = the whole remote screen fits.
    #[cfg(test)]
    pub fn zoom(&self) -> f32 {
        self.scale() / self.fit()
    }

    fn fit(&self) -> f32 {
        (self.sw / self.rw).min(self.sh / self.rh)
    }

    /// Height of the surface not covered.
    fn vh(&self) -> f32 {
        (self.sh - self.inset).max(1.0)
    }

    /// `scale` within what this surface allows: from the whole screen to large pixels.
    fn allowed(&self, scale: f32) -> f32 {
        let fit = self.fit();
        scale.clamp(fit, MAX_PIXEL_SCALE.max(2.0 * fit))
    }

    /// Surface pixels per remote pixel.
    pub fn scale(&self) -> f32 {
        self.allowed(self.zoomed)
    }

    /// The remote point at the centre of the visible part of the surface: as wanted, but the
    /// screen stays on it, centred along an axis where it fits, else edge to edge.
    fn centre(&self) -> (f32, f32) {
        let s = self.scale();
        let axis = |c: f32, half_visible: f32, len: f32| {
            if len <= 2.0 * half_visible { len / 2.0 } else { c.clamp(half_visible, len - half_visible) }
        };
        (axis(self.cx, self.sw / 2.0 / s, self.rw), axis(self.cy, self.vh() / 2.0 / s, self.rh))
    }

    /// A new surface size: the zoom and the remote point in the middle stay as they are wanted.
    pub fn set_surface(&mut self, sw: f32, sh: f32) {
        (self.sw, self.sh) = (sw.max(1.0), sh.max(1.0));
        self.inset = self.inset.min(self.sh - 1.0);
    }

    /// `px` surface pixels at the bottom are covered from now on (0: none). Fitting stays by the
    /// whole surface: the keyboard coming and going does not resize the picture, it can be moved
    /// up from behind the keyboard instead.
    pub fn set_inset(&mut self, px: f32) {
        let px = if px.is_finite() { px.clamp(0.0, self.sh - 1.0) } else { 0.0 };
        if px != self.inset {
            // The picture stays where it is on the surface as far as it may.
            let before = self.vh();
            let (cx, cy) = self.centre();
            self.inset = px;
            (self.cx, self.cy) = (cx, cy + (self.vh() - before) / 2.0 / self.scale());
        }
    }

    /// A new remote size: the same screen at another scale looks as it did, and of another one
    /// (another monitor) all shows.
    pub fn set_remote(&mut self, rw: f32, rh: f32) {
        let (rw, rh) = (rw.max(1.0), rh.max(1.0));
        let by = rw / self.rw;
        if (self.rh * by - rh).abs() <= 1.0 {
            (self.cx, self.cy, self.zoomed) = (self.cx * by, self.cy * by, self.zoomed / by);
            (self.rw, self.rh) = (rw, rh);
        } else {
            (self.rw, self.rh) = (rw, rh);
            self.reset();
        }
    }

    /// The remote screen's rectangle on the surface: left, top, width, height.
    pub fn rect(&self) -> (f32, f32, f32, f32) {
        let s = self.scale();
        let (cx, cy) = self.centre();
        (self.sw / 2.0 - cx * s, self.vh() / 2.0 - cy * s, self.rw * s, self.rh * s)
    }

    /// The remote point under surface point (`x`, `y`), not limited to the screen.
    fn remote_unclamped(&self, x: f32, y: f32) -> (f32, f32) {
        let (l, t, _, _) = self.rect();
        let s = self.scale();
        ((x - l) / s, (y - t) / s)
    }

    /// The remote pixel under surface point (`x`, `y`), the nearest one if outside the screen.
    pub fn to_remote(&self, x: f32, y: f32) -> (f32, f32) {
        let (rx, ry) = self.remote_unclamped(x, y);
        (rx.clamp(0.0, self.rw - 1.0), ry.clamp(0.0, self.rh - 1.0))
    }

    pub fn to_surface(&self, rx: f32, ry: f32) -> (f32, f32) {
        let (l, t, _, _) = self.rect();
        let s = self.scale();
        (l + rx * s, t + ry * s)
    }

    /// Whether remote point (`rx`, `ry`) is on the visible part of the surface.
    pub fn shows(&self, rx: f32, ry: f32) -> bool {
        let (x, y) = self.to_surface(rx, ry);
        (0.0..=self.sw).contains(&x) && (0.0..=self.vh()).contains(&y)
    }

    /// Zooms by `factor` around surface point (`fx`, `fy`), which keeps showing the same remote point.
    pub fn zoom_at(&mut self, fx: f32, fy: f32, factor: f32) {
        if !factor.is_finite() || factor <= 0.0 {
            return;
        }
        let (rx, ry) = self.remote_unclamped(fx, fy);
        let s = self.allowed(self.scale() * factor);
        // Out as far as it goes is the whole screen, on any other surface too.
        self.zoomed = if s > self.fit() { s } else { 0.0 };
        (self.cx, self.cy) = (rx - (fx - self.sw / 2.0) / s, ry - (fy - self.vh() / 2.0) / s);
        (self.cx, self.cy) = self.centre();
    }

    /// Moves the picture by (`dx`, `dy`) surface pixels, as a finger drags it.
    pub fn pan(&mut self, dx: f32, dy: f32) {
        let s = self.scale();
        let (cx, cy) = self.centre();
        (self.cx, self.cy) = (cx - dx / s, cy - dy / s);
        (self.cx, self.cy) = self.centre();
    }

    /// Scrolls the picture as little as needed to show remote point (`rx`, `ry`) at least
    /// `margin` surface pixels inside the edges of its visible part.
    pub fn follow(&mut self, rx: f32, ry: f32, margin: f32) {
        let (x, y) = self.to_surface(rx, ry);
        let vh = self.vh();
        let m = margin.min(self.sw / 2.0).min(vh / 2.0);
        let dx = if x < m { m - x } else if x > self.sw - m { self.sw - m - x } else { 0.0 };
        let dy = if y < m { m - y } else if y > vh - m { vh - m - y } else { 0.0 };
        if dx != 0.0 || dy != 0.0 {
            self.pan(dx, dy);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: (f32, f32), b: (f32, f32)) -> bool {
        (a.0 - b.0).abs() < 0.01 && (a.1 - b.1).abs() < 0.01
    }

    #[test]
    fn fits_and_letterboxes() {
        // A 16:9 screen on a 2400x1080 landscape phone: full height, bars left and right.
        let v = View::new(2400.0, 1080.0, 1920.0, 1080.0);
        assert_eq!(v.scale(), 1.0);
        assert_eq!(v.rect(), (240.0, 0.0, 1920.0, 1080.0));
        assert!(close(v.to_remote(240.0, 0.0), (0.0, 0.0)));
        assert!(close(v.to_remote(0.0, 2000.0), (0.0, 1079.0)), "outside points clamp to the screen");
        assert!(close(v.to_surface(960.0, 540.0), (1200.0, 540.0)));
    }

    #[test]
    fn zoom_keeps_the_focus_still_and_stays_in_bounds() {
        let mut v = View::new(1000.0, 1000.0, 1000.0, 1000.0);
        let focus = (700.0, 600.0);
        let before = v.to_remote(focus.0, focus.1);
        v.zoom_at(focus.0, focus.1, 2.0);
        assert_eq!(v.zoom(), 2.0);
        assert!(close(v.to_remote(focus.0, focus.1), before));

        // Where the screen fits along an axis it stays centred there, focus or not.
        let mut v = View::new(1000.0, 1000.0, 2000.0, 1000.0);
        assert_eq!(v.scale(), 0.5);
        v.zoom_at(700.0, 600.0, 1.5);
        assert!(close(v.to_surface(1000.0, 500.0), (v.to_surface(1000.0, 500.0).0, 500.0)));
        // Zooming out past the fit snaps back to the whole screen, centred.
        v.zoom_at(10.0, 10.0, 0.1);
        assert_eq!(v.zoom(), 1.0);
        assert_eq!(v.rect(), (0.0, 250.0, 1000.0, 500.0));
        // Never beyond 4 surface pixels per remote pixel.
        v.zoom_at(500.0, 500.0, 1000.0);
        assert!((v.scale() - 4.0).abs() < 1e-4);
    }

    #[test]
    fn panning_stops_at_the_edges() {
        let mut v = View::new(1000.0, 500.0, 1000.0, 500.0);
        v.zoom_at(0.0, 0.0, 2.0);
        assert!(close(v.to_remote(0.0, 0.0), (0.0, 0.0)));
        v.pan(500.0, 500.0); // dragging right/down shows more of the left/top: none left
        assert!(close(v.to_remote(0.0, 0.0), (0.0, 0.0)));
        v.pan(-10_000.0, -10_000.0);
        assert!(close(v.to_remote(999.0, 499.0), (999.0, 499.0)));
        let (l, t, w, h) = v.rect();
        assert!((l + w - 1000.0).abs() < 0.01 && (t + h - 500.0).abs() < 0.01, "right and bottom edges meet the surface's");
    }

    #[test]
    fn follow_scrolls_just_enough() {
        let mut v = View::new(1000.0, 1000.0, 1000.0, 1000.0);
        v.zoom_at(500.0, 500.0, 4.0);
        let r = (900.0, 500.0);
        v.follow(r.0, r.1, 50.0);
        let (x, y) = v.to_surface(r.0, r.1);
        assert!((x - 950.0).abs() < 0.01 && (y - 500.0).abs() < 0.01, "({x}, {y})");
        // Already visible: nothing moves.
        let before = v.clone();
        v.follow(880.0, 480.0, 50.0);
        assert_eq!(v, before);
    }

    #[test]
    fn a_keyboard_covering_the_bottom_lets_the_picture_move_up() {
        // Landscape, fitted at full height: with the keyboard over the lower 400 pixels the
        // picture keeps its size and can be moved up until its bottom row shows above the keys.
        let mut v = View::new(2400.0, 1080.0, 1920.0, 1080.0);
        v.set_inset(400.0);
        assert_eq!(v.scale(), 1.0);
        assert_eq!(v.rect().1, 0.0, "the top stays where it was");
        v.pan(0.0, -10_000.0);
        let (_, t, _, h) = v.rect();
        assert!((t + h - 680.0).abs() < 0.01, "bottom edge meets the keyboard: {}", t + h);
        // The pointer low on the screen is brought above the keyboard.
        let mut v = View::new(2400.0, 1080.0, 1920.0, 1080.0);
        v.set_inset(400.0);
        v.follow(960.0, 1000.0, 50.0);
        assert!((v.to_surface(960.0, 1000.0).1 - 630.0).abs() < 0.01);
        // Gone again: back within the whole surface.
        v.set_inset(0.0);
        let (_, t, _, h) = v.rect();
        assert!(t <= 0.0 && t + h >= 1080.0);

        // Portrait, where the picture fits above the keyboard: centred in what is left.
        let mut v = View::new(1080.0, 2400.0, 1920.0, 1080.0);
        let h = v.rect().3;
        v.set_inset(1000.0);
        assert!((v.rect().1 - (1400.0 - h) / 2.0).abs() < 0.01);
        // A covered surface taller than itself is not taken.
        v.set_inset(5000.0);
        assert!(v.rect().1.is_finite() && v.vh() >= 1.0);
    }

    #[test]
    fn folding_and_turning_keep_the_size_of_things_and_come_back() {
        // Unfolded, zoomed in on a corner.
        let mut v = View::new(1812.0, 2176.0, 3840.0, 2160.0);
        v.zoom_at(0.0, 0.0, 2.0);
        v.pan(10_000.0, 10_000.0);
        let (scale, rect) = (v.scale(), v.rect());
        assert!(v.shows(0.0, 0.0) && !v.shows(3839.0, 0.0));
        v.set_surface(904.0, 2316.0); // folded
        assert_eq!(v.scale(), scale, "text is as large as before");
        v.set_surface(2316.0, 904.0); // turned
        let (l, t, w, h) = v.rect();
        assert!(l <= 0.0 && t <= 0.0 && l + w >= 2316.0 && t + h >= 904.0, "still covers the surface where it can");
        v.set_surface(1812.0, 2176.0);
        assert_eq!(v.rect(), rect, "as it was");

        // Zoomed in a little when folded, less than the unfolded screen fits: all of it shows
        // there, and folded again it is as before.
        let mut v = View::new(904.0, 2316.0, 3840.0, 2160.0);
        v.zoom_at(452.0, 1158.0, 1.5);
        let rect = v.rect();
        v.set_surface(1812.0, 2176.0);
        assert_eq!(v.zoom(), 1.0);
        v.set_surface(904.0, 2316.0);
        assert_eq!(v.rect(), rect);

        // Zoomed out it is the whole screen, whatever the surface.
        v.zoom_at(452.0, 1158.0, 0.1);
        v.set_surface(1812.0, 2176.0);
        v.set_surface(904.0, 2316.0);
        assert_eq!(v.zoom(), 1.0);
    }

    #[test]
    fn another_scale_looks_the_same_and_another_screen_shows_whole() {
        let mut v = View::new(1080.0, 2400.0, 3840.0, 2160.0);
        v.zoom_at(300.0, 1100.0, 3.0);
        let rect = v.rect();
        v.set_remote(1920.0, 1080.0);
        let r = v.rect();
        assert!(close((r.0, r.1), (rect.0, rect.1)) && close((r.2, r.3), (rect.2, rect.3)), "{r:?} {rect:?}");
        v.set_remote(1920.0, 1080.0);
        assert_eq!(v.rect(), r);
        v.set_remote(1920.0, 1200.0);
        assert_eq!(v.zoom(), 1.0);
        assert!(close(v.to_surface(960.0, 600.0), (540.0, 1200.0)));
    }
}
