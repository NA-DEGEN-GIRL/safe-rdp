//! Touch gestures to mouse input. Two ways to work the remote pointer:
//!
//! * Trackpad (default): the phone is a touchpad. One finger moves the pointer from where it is,
//!   a tap clicks, a long press holds the left button down until the finger lifts (to drag), and
//!   so does a finger put down again right after a tap (tap and drag). A tap's button goes up a
//!   moment late for that (`DOUBLE_TAP_MS`); two taps are a double click. The view scrolls along
//!   when the pointer nears an edge.
//! * Direct: the pointer goes where the finger touches. A tap clicks there, dragging drags with
//!   the left button, a long press right-clicks.
//!
//! In both, two fingers scroll (dragged) or zoom the view (pinched; moving them pans), a
//! two-finger tap right-clicks and a three-finger tap middle-clicks. What is scrolled follows the
//! fingers, and rolls on when they lift while moving, until the next touch.
//!
//! The host's own pointer may be elsewhere (moved there, or never moved by this viewer): whatever
//! acts at the pointer sends its position first.
//!
//! Times are milliseconds, positions surface pixels; `View` maps them to the remote screen.

use crate::view::View;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    Trackpad,
    Direct,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    /// Pointer to this remote pixel.
    Move(u16, u16),
    Button(u8, bool),
    Wheel { delta: i16, horizontal: bool },
    /// A long press took effect: the phone should buzz.
    Haptic,
}

pub const BTN_LEFT: u8 = 0;
pub const BTN_RIGHT: u8 = 1;
pub const BTN_MIDDLE: u8 = 2;

/// A press shorter than this, without moving, is a tap.
const TAP_MS: u64 = 300;
/// A press held this long without moving is a long press.
const LONG_MS: u64 = 400;
/// Trackpad: a finger put down this soon after a tap carries on with the tap's button held. A
/// click takes effect this much later, so it is no longer than two quick taps need.
const DOUBLE_TAP_MS: u64 = 180;
/// Direct: a tap this soon after another and this close to it (dp) is at the same place, or the
/// host would not take the two for a double click.
const SAME_PLACE_MS: u64 = 300;
const SAME_PLACE_DP: f32 = 12.0;
/// Movement (dp) a finger may make and still be tapping.
const SLOP_DP: f32 = 8.0;
/// Trackpad: movement (dp) within which a finger counts as held still; beyond it the pointer
/// follows, back to its place should it have been a tap after all.
const STILL_DP: f32 = 3.0;
/// The fingers' distance is easier to keep than their place: a pinch wins over a scroll with a
/// little less movement.
const PINCH_BIAS: f32 = 1.2;
const WHEEL_NOTCH: f32 = 120.0;
/// A wheel notch scrolls most pages by about a hundred pixels where the screen is 1080 high, and
/// by more where everything on it is drawn larger: by this share of the screen's shorter side.
const NOTCH_SHARE: f32 = 1.0 / 11.0;
/// A scroll rolls on if the fingers left faster than this (dp per ms), and ends below that.
const ROLL_FROM: f32 = 0.3;
const ROLL_UNTIL: f32 = 0.05;
/// How quickly it slows down: to a third in this time.
const ROLL_MS: f32 = 325.0;
/// The fingers' speed is an average over about this long; still for longer, they have stopped.
const SPEED_MS: f32 = 25.0;
const STOPPED_MS: u64 = 40;
/// Time between two steps of a rolling scroll.
const STEP_MS: u64 = 16;
/// The view keeps the trackpad pointer this far (dp) inside its edges.
pub const FOLLOW_MARGIN_DP: f32 = 48.0;

#[derive(Clone, Copy, Debug)]
struct Finger {
    id: i32,
    x: f32,
    y: f32,
    /// When it was last heard of.
    t: u64,
    start: (f32, f32),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Two {
    Undecided,
    Scroll,
    Pinch,
}

/// One finger down.
#[derive(Clone, Copy, Debug)]
struct One {
    start: u64,
    /// Where the pointer was before.
    origin: (f32, f32),
    /// Trackpad: the pointer follows the finger.
    follows: bool,
    /// It moved too far for a tap.
    moved: bool,
    /// It holds the left button.
    held: bool,
    /// Its long press took effect.
    long: bool,
    /// Trackpad: put down within `DOUBLE_TAP_MS` of a tap, whose button it holds.
    again: bool,
    /// It stopped a scroll that rolled on, and is no tap or long press.
    stopped: bool,
}

/// Two fingers or more.
#[derive(Clone, Copy, Debug)]
struct Multi {
    start: u64,
    kind: Two,
    moved: bool,
    most: usize,
    centre: (f32, f32),
    dist: f32,
    /// How much of the movement along each axis scrolls: a scroll that begins up or down, or
    /// sideways, does not wander off to the side.
    axes: (f32, f32),
}

#[derive(Clone, Copy, Debug)]
enum Gesture {
    None,
    One(One),
    Multi(Multi),
    /// Some fingers lifted from a multi-finger gesture: the rest do nothing until all are up.
    Spent,
}

pub struct Touch {
    pub mode: Mode,
    /// The pointer is on something that opens at a click (the hand cursor): a tap clicks at once
    /// there, without waiting for a finger that might drag it.
    pub link: bool,
    /// Surface pixels per dp.
    density: f32,
    fingers: Vec<Finger>,
    gesture: Gesture,
    /// The remote pointer, in remote pixels.
    pointer: (f32, f32),
    /// Wheel movement not sent yet (a fraction of a unit).
    wheel: (f32, f32),
    last_move: u64,
    /// How fast the scrolling fingers move, or the scroll rolls on (surface pixels per ms).
    speed: (f32, f32),
    /// A scroll rolls on: its last step.
    rolling: Option<u64>,
    /// Trackpad: the left button is down from a tap that ended at this time; `tick` lets it go
    /// once no finger came down again in time.
    tap_held: Option<u64>,
    /// Direct: when the last tap ended.
    last_tap: Option<u64>,
}

impl Touch {
    pub fn new(mode: Mode, density: f32) -> Touch {
        Touch {
            mode,
            link: false,
            density: density.max(0.5),
            fingers: Vec::new(),
            gesture: Gesture::None,
            pointer: (0.0, 0.0),
            wheel: (0.0, 0.0),
            last_move: 0,
            speed: (0.0, 0.0),
            rolling: None,
            tap_held: None,
            last_tap: None,
        }
    }

    pub fn pointer(&self) -> (f32, f32) {
        self.pointer
    }

    /// Puts the pointer somewhere (a mouse moved it, or the screen changed).
    pub fn set_pointer(&mut self, view: &View, rx: f32, ry: f32) {
        self.pointer = (rx.clamp(0.0, view.rw - 1.0), ry.clamp(0.0, view.rh - 1.0));
    }

    fn move_action(&self) -> Action {
        Action::Move(self.pointer.0.round() as u16, self.pointer.1.round() as u16)
    }

    fn click(&self, out: &mut Vec<Action>, button: u8) {
        out.push(Action::Button(button, true));
        out.push(Action::Button(button, false));
    }

    /// Centre of the first two fingers and their distance.
    fn pair(&self) -> ((f32, f32), f32) {
        let (a, b) = (self.fingers[0], self.fingers[1]);
        between((a.x, a.y), (b.x, b.y))
    }

    /// Starts to measure the fingers afresh, for a pinch or a scroll.
    fn multi(&mut self, start: u64, moved: bool, t: u64) {
        for f in &mut self.fingers {
            f.start = (f.x, f.y);
        }
        let (centre, dist) = self.pair();
        self.gesture = Gesture::Multi(Multi { start, kind: Two::Undecided, moved, most: 2, centre, dist, axes: (1.0, 1.0) });
        self.wheel = (0.0, 0.0);
        self.last_move = t;
    }

    /// Scrolls by as many surface pixels as the fingers moved: what is under them follows.
    fn scroll(&mut self, view: &View, dx: f32, dy: f32, out: &mut Vec<Action>) {
        let per_px = WHEEL_NOTCH / (view.rw.min(view.rh) * NOTCH_SHARE * view.scale());
        self.wheel.0 -= dx * per_px;
        self.wheel.1 += dy * per_px;
        for (acc, horizontal) in [(&mut self.wheel.1, false), (&mut self.wheel.0, true)] {
            let whole = acc.trunc();
            if whole != 0.0 {
                *acc -= whole;
                out.push(Action::Wheel { delta: whole.clamp(-30_000.0, 30_000.0) as i16, horizontal });
            }
        }
    }

    pub fn down(&mut self, view: &mut View, id: i32, x: f32, y: f32, t: u64) -> Vec<Action> {
        let mut out = Vec::new();
        self.fingers.retain(|f| f.id != id);
        self.fingers.push(Finger { id, x, y, t, start: (x, y) });
        let stopped = self.rolling.take().is_some();
        match (self.fingers.len(), self.gesture) {
            (1, _) => {
                // The button a tap holds: taken over in time, else let go first.
                let again = match self.tap_held.take() {
                    Some(at) if t.saturating_sub(at) < DOUBLE_TAP_MS && self.mode == Mode::Trackpad => true,
                    Some(_) => {
                        out.push(Action::Button(BTN_LEFT, false));
                        false
                    }
                    None => false,
                };
                let origin = self.pointer;
                self.gesture = Gesture::One(One { start: t, origin, follows: false, moved: false, held: again, long: false, again, stopped });
                self.last_move = t;
                if self.mode == Mode::Direct {
                    let (px, py) = view.to_surface(origin.0, origin.1);
                    let near = (x - px).hypot(y - py) < SAME_PLACE_DP * self.density;
                    let soon = self.last_tap.take().is_some_and(|at| t.saturating_sub(at) < SAME_PLACE_MS);
                    if !(near && soon) {
                        let (rx, ry) = view.to_remote(x, y);
                        self.set_pointer(view, rx, ry);
                    }
                    out.push(self.move_action());
                }
            }
            (2, Gesture::One(one)) => {
                if one.held {
                    out.push(Action::Button(BTN_LEFT, false));
                }
                if one.follows && !one.moved {
                    // It only came down before the other one did.
                    self.set_pointer(view, one.origin.0, one.origin.1);
                    out.push(self.move_action());
                }
                self.multi(one.start, one.moved || one.stopped, t);
            }
            (n, Gesture::Multi(m)) => {
                // Measured afresh: the pair `pair` takes may now include the new finger.
                let (centre, dist) = self.pair();
                self.gesture = Gesture::Multi(Multi { most: m.most.max(n), centre, dist, ..m });
            }
            // A finger put back after a pinch or scroll: pinch (or scroll) again, no tap.
            (2, Gesture::Spent) => self.multi(t, true, t),
            _ => {}
        }
        out
    }

    pub fn moved(&mut self, view: &mut View, id: i32, x: f32, y: f32, t: u64) -> Vec<Action> {
        let mut out = Vec::new();
        let Some(f) = self.fingers.iter_mut().find(|f| f.id == id) else { return out };
        let (dx, dy) = (x - f.x, y - f.y);
        (f.x, f.y, f.t) = (x, y, t);
        let away = (x - f.start.0).hypot(y - f.start.1) / self.density;
        let dt = t.saturating_sub(self.last_move).max(1) as f32;
        match self.gesture {
            Gesture::One(mut one) => {
                one.moved |= away > SLOP_DP;
                match self.mode {
                    Mode::Trackpad => {
                        // With a tap's button held, only a clear movement is a drag: two taps
                        // must not drag what they click.
                        one.follows |= one.moved || (away > STILL_DP && !one.again);
                        if one.follows {
                            let by = gain(dx.hypot(dy) / self.density / dt) / view.scale();
                            let before = self.move_action();
                            self.set_pointer(view, self.pointer.0 + dx * by, self.pointer.1 + dy * by);
                            view.follow(self.pointer.0, self.pointer.1, FOLLOW_MARGIN_DP * self.density);
                            if self.move_action() != before {
                                out.push(self.move_action());
                            }
                        }
                    }
                    Mode::Direct if one.moved && !one.long => {
                        if !one.held {
                            out.push(Action::Button(BTN_LEFT, true));
                            one.held = true;
                        }
                        let (rx, ry) = view.to_remote(x, y);
                        self.set_pointer(view, rx, ry);
                        // Zoomed in, dragging to an edge scrolls the view on.
                        view.follow(rx, ry, FOLLOW_MARGIN_DP * self.density);
                        out.push(self.move_action());
                    }
                    Mode::Direct => {}
                }
                self.gesture = Gesture::One(one);
                self.last_move = t;
            }
            Gesture::Multi(mut m) => {
                m.moved |= away > SLOP_DP;
                // The fingers of one event come one after the other: measured before the second
                // has moved too, two that move side by side would seem to pinch.
                if self.fingers.len() >= 2 && self.fingers[0].t == self.fingers[1].t {
                    let (c, d) = self.pair();
                    if m.kind == Two::Undecided && m.most == 2 {
                        let (centre, dist) = between(self.fingers[0].start, self.fingers[1].start);
                        // How far each finger went towards the other, and both together.
                        let pinch = (d - dist).abs() / 2.0;
                        let pan = (c.0 - centre.0).hypot(c.1 - centre.1);
                        if pinch.max(pan) > SLOP_DP * self.density {
                            m.kind = if pinch * PINCH_BIAS >= pan { Two::Pinch } else { Two::Scroll };
                            self.speed = (0.0, 0.0);
                            if m.kind == Two::Scroll {
                                let (x, y) = ((c.0 - centre.0).abs(), (c.1 - centre.1).abs());
                                m.axes = if y > 2.0 * x { (0.0, 1.0) } else if x > 2.0 * y { (1.0, 0.0) } else { (1.0, 1.0) };
                                out.push(self.move_action());
                            }
                        }
                    }
                    let (dx, dy) = (c.0 - m.centre.0, c.1 - m.centre.1);
                    match m.kind {
                        Two::Pinch => {
                            view.zoom_at(c.0, c.1, d / m.dist);
                            view.pan(dx, dy);
                        }
                        Two::Scroll => {
                            let (dx, dy) = (dx * m.axes.0, dy * m.axes.1);
                            self.scroll(view, dx, dy, &mut out);
                            let old = (-dt / SPEED_MS).exp();
                            self.speed.0 = self.speed.0 * old + dx / dt * (1.0 - old);
                            self.speed.1 = self.speed.1 * old + dy / dt * (1.0 - old);
                        }
                        Two::Undecided => {}
                    }
                    (m.centre, m.dist) = (c, d);
                    self.last_move = t;
                }
                self.gesture = Gesture::Multi(m);
            }
            Gesture::None | Gesture::Spent => {}
        }
        out
    }

    pub fn up(&mut self, view: &mut View, id: i32, t: u64) -> Vec<Action> {
        let mut out = Vec::new();
        let Some(i) = self.fingers.iter().position(|f| f.id == id) else { return out };
        let f = self.fingers.remove(i);
        let left = self.fingers.len();
        match self.gesture {
            Gesture::One(one) => {
                let tap = !one.moved && !one.long && !one.stopped && t.saturating_sub(one.start) < TAP_MS;
                if one.held {
                    out.push(Action::Button(BTN_LEFT, false));
                    if one.again && tap {
                        // The second tap of two: a double click.
                        self.click(&mut out, BTN_LEFT);
                    }
                } else if tap && self.mode == Mode::Trackpad {
                    self.set_pointer(view, one.origin.0, one.origin.1);
                    out.push(self.move_action());
                    if self.link {
                        self.click(&mut out, BTN_LEFT);
                    } else {
                        out.push(Action::Button(BTN_LEFT, true));
                        self.tap_held = Some(t);
                    }
                } else if tap {
                    self.click(&mut out, BTN_LEFT);
                    self.last_tap = Some(t);
                }
                self.gesture = Gesture::None;
            }
            Gesture::Multi(m) => {
                if left == 0 {
                    let tap = !m.moved && m.kind == Two::Undecided && t.saturating_sub(m.start) < TAP_MS + 100;
                    if tap {
                        if self.mode == Mode::Direct {
                            let (rx, ry) = view.to_remote(f.x, f.y);
                            self.set_pointer(view, rx, ry);
                        }
                        out.push(self.move_action());
                        self.click(&mut out, if m.most >= 3 { BTN_MIDDLE } else { BTN_RIGHT });
                    }
                    self.gesture = Gesture::None;
                } else if left == 1 {
                    let quick = self.speed.0.hypot(self.speed.1) > ROLL_FROM * self.density;
                    if m.kind == Two::Scroll && quick && t.saturating_sub(self.last_move) < STOPPED_MS {
                        self.rolling = Some(t);
                    }
                    // The last finger left down does nothing: lifting one of two after a pinch
                    // must not move the pointer.
                    if m.kind != Two::Undecided || m.moved {
                        self.gesture = Gesture::Spent;
                    }
                } else {
                    // Two or more left: measure the pair they now make, or the next move jumps.
                    let (centre, dist) = self.pair();
                    self.gesture = Gesture::Multi(Multi { centre, dist, ..m });
                }
            }
            Gesture::Spent if left == 0 => self.gesture = Gesture::None,
            _ => {}
        }
        out
    }

    /// The time a long press takes effect, if this can still become one. Not where the button is
    /// held already (a finger put down again after a tap).
    fn long_press(&self) -> Option<u64> {
        match self.gesture {
            Gesture::One(o) if !(o.moved || o.follows || o.held || o.long || o.stopped) => Some(o.start + LONG_MS),
            _ => None,
        }
    }

    /// In how many ms `tick` has something to do, if nothing else happens.
    pub fn due(&self, t: u64) -> Option<u64> {
        let tap = self.tap_held.map(|at| at + DOUBLE_TAP_MS);
        let roll = self.rolling.map(|at| at + STEP_MS);
        [self.long_press(), tap, roll].into_iter().flatten().min().map(|at| at.saturating_sub(t).max(1))
    }

    /// Time passing: a long press takes effect, a tap's held button goes up, a scroll rolls on.
    pub fn tick(&mut self, view: &View, t: u64) -> Vec<Action> {
        let mut out = Vec::new();
        if self.tap_held.is_some_and(|at| t.saturating_sub(at) >= DOUBLE_TAP_MS) {
            self.tap_held = None;
            out.push(Action::Button(BTN_LEFT, false));
        }
        if let Some(at) = self.rolling {
            let old = (-(t.saturating_sub(at) as f32) / ROLL_MS).exp();
            let (vx, vy) = self.speed;
            self.scroll(view, vx * ROLL_MS * (1.0 - old), vy * ROLL_MS * (1.0 - old), &mut out);
            self.speed = (vx * old, vy * old);
            self.rolling = (self.speed.0.hypot(self.speed.1) > ROLL_UNTIL * self.density).then_some(t);
        }
        if self.long_press().is_some_and(|at| t >= at)
            && let Gesture::One(one) = &mut self.gesture
        {
            one.long = true;
            one.held = self.mode == Mode::Trackpad;
            out.push(Action::Haptic);
            match self.mode {
                Mode::Trackpad => {
                    out.push(self.move_action());
                    out.push(Action::Button(BTN_LEFT, true));
                }
                Mode::Direct => self.click(&mut out, BTN_RIGHT),
            }
        }
        out
    }

    /// The system took the touch stream away (or a mouse takes over): lets go of a held button.
    pub fn cancel(&mut self) -> Vec<Action> {
        let mut out = Vec::new();
        if let Gesture::One(One { held: true, .. }) = self.gesture {
            out.push(Action::Button(BTN_LEFT, false));
        }
        if self.tap_held.take().is_some() {
            out.push(Action::Button(BTN_LEFT, false));
        }
        self.fingers.clear();
        self.gesture = Gesture::None;
        self.rolling = None;
        out
    }
}

/// The middle between two points, and how far apart they are.
fn between(a: (f32, f32), b: (f32, f32)) -> ((f32, f32), f32) {
    (((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0), (a.0 - b.0).hypot(a.1 - b.1).max(1.0))
}

/// How far the trackpad pointer goes for a finger's movement, by its speed (dp per ms): less than
/// the finger when it goes slowly, to hit something small, and further when it is quick.
fn gain(speed: f32) -> f32 {
    if speed < 0.25 { 0.4 + 2.4 * speed } else { 1.0 + ((speed - 0.25) * 0.5).min(1.5) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Action::*;

    /// 1:1 scale, density 1 (a tap may stray 8 px); a wheel notch is 500 / 11 px.
    fn setup(mode: Mode) -> (Touch, View) {
        let v = View::new(1000.0, 500.0, 1000.0, 500.0);
        let mut t = Touch::new(mode, 1.0);
        t.set_pointer(&v, 100.0, 100.0);
        (t, v)
    }

    /// Fingers 0 and 1 moved by one event, one after the other as the app reports them.
    fn both(t: &mut Touch, v: &mut View, a: (f32, f32), b: (f32, f32), at: u64) -> Vec<Action> {
        let mut out = t.moved(v, 0, a.0, a.1, at);
        out.extend(t.moved(v, 1, b.0, b.1, at));
        out
    }

    /// The vertical wheel movement among the actions.
    fn wheel(a: &[Action]) -> i32 {
        a.iter().map(|a| if let Wheel { delta, horizontal: false } = a { *delta as i32 } else { 0 }).sum()
    }

    /// Lets time pass as the app does, until nothing is due: what happened, and when it ended.
    fn run(t: &mut Touch, v: &View, mut at: u64) -> (Vec<Action>, u64) {
        let mut out = Vec::new();
        while let Some(ms) = t.due(at) {
            at += ms;
            out.extend(t.tick(v, at));
        }
        (out, at)
    }

    #[test]
    fn trackpad_tap_clicks_where_the_pointer_is() {
        let (mut t, mut v) = setup(Mode::Trackpad);
        assert_eq!(t.down(&mut v, 0, 500.0, 300.0, 0), []);
        assert_eq!(t.moved(&mut v, 0, 502.0, 302.0, 50), [], "a finger is never quite still");
        // The button goes up once no finger comes down again in time.
        assert_eq!(t.up(&mut v, 0, 100), [Move(100, 100), Button(BTN_LEFT, true)]);
        assert_eq!(t.tick(&v, 100 + DOUBLE_TAP_MS - 1), []);
        assert_eq!(run(&mut t, &v, 110), (vec![Button(BTN_LEFT, false)], 100 + DOUBLE_TAP_MS));
        // Too long a press without a long press firing (no tick) is no tap either.
        t.down(&mut v, 1, 500.0, 300.0, 1000);
        assert_eq!(t.up(&mut v, 1, 1000 + TAP_MS), []);
        // A finger put down too late lets the tap's button go first, without its tick.
        t.down(&mut v, 0, 500.0, 300.0, 2000);
        t.up(&mut v, 0, 2050);
        assert_eq!(t.down(&mut v, 0, 500.0, 300.0, 2050 + DOUBLE_TAP_MS), [Button(BTN_LEFT, false)]);
        t.cancel();
        // On a link there is nothing to drag: the click is over at once.
        t.link = true;
        t.down(&mut v, 0, 500.0, 300.0, 3000);
        assert_eq!(t.up(&mut v, 0, 3050), [Move(100, 100), Button(BTN_LEFT, true), Button(BTN_LEFT, false)]);
        assert_eq!(t.due(3050), None);
    }

    #[test]
    fn a_tap_that_strays_clicks_where_it_began() {
        let (mut t, mut v) = setup(Mode::Trackpad);
        t.down(&mut v, 0, 500.0, 300.0, 0);
        let a = t.moved(&mut v, 0, 506.0, 300.0, 40);
        assert!(matches!(a[..], [Move(101..=110, 100)]), "{a:?}");
        assert_eq!(t.up(&mut v, 0, 90), [Move(100, 100), Button(BTN_LEFT, true)]);
        run(&mut t, &v, 90);
        // The same, slowly: a small step of the pointer, and neither a click nor a long press.
        t.down(&mut v, 0, 500.0, 300.0, 1000);
        t.moved(&mut v, 0, 506.0, 300.0, 1200);
        assert_eq!(t.due(1200), None);
        assert_eq!(t.up(&mut v, 0, 1000 + TAP_MS), []);
        assert!(t.pointer().0 > 101.0);
    }

    #[test]
    fn trackpad_double_tap_clicks_twice_and_tap_and_drag_drags() {
        let (mut t, mut v) = setup(Mode::Trackpad);
        t.down(&mut v, 0, 500.0, 300.0, 0);
        assert_eq!(t.up(&mut v, 0, 80), [Move(100, 100), Button(BTN_LEFT, true)]);
        assert_eq!(t.down(&mut v, 0, 520.0, 310.0, 200), [], "the tap's button is taken over");
        assert_eq!(t.moved(&mut v, 0, 525.0, 310.0, 230), [], "two taps drag nothing");
        assert_eq!(
            t.up(&mut v, 0, 260),
            [Button(BTN_LEFT, false), Button(BTN_LEFT, true), Button(BTN_LEFT, false)],
            "two clicks: a double click"
        );
        assert_eq!(t.due(260), None);

        // Tap, then down again and move: one press, dragged, let go when the finger lifts.
        t.down(&mut v, 0, 500.0, 300.0, 3000);
        t.up(&mut v, 0, 3080);
        t.down(&mut v, 0, 500.0, 300.0, 3200);
        let a = t.moved(&mut v, 0, 540.0, 300.0, 4000);
        assert!(matches!(a[..], [Move(..)]), "{a:?}");
        assert_eq!(t.due(4000), None, "no long press on top of the held button");
        assert_eq!(t.up(&mut v, 0, 4100), [Button(BTN_LEFT, false)]);
        assert_eq!(t.due(4100), None);

        // A held tap is let go when the touch stream is taken away.
        t.down(&mut v, 0, 500.0, 300.0, 10_000);
        t.up(&mut v, 0, 10_050);
        assert_eq!(t.cancel(), [Button(BTN_LEFT, false)]);
        assert_eq!(t.due(10_050), None);
    }

    #[test]
    fn trackpad_moves_finely_when_slow_and_far_when_quick() {
        let (mut t, mut v) = setup(Mode::Trackpad);
        t.down(&mut v, 0, 500.0, 300.0, 0);
        assert_eq!(t.moved(&mut v, 0, 520.0, 300.0, 1000), [Move(109, 100)], "less than half the way");
        assert_eq!(t.moved(&mut v, 0, 520.5, 300.0, 1100), [], "the pointer is still on the same pixel");
        assert_eq!(t.moved(&mut v, 0, 620.5, 300.0, 1150), [Move(297, 100)], "almost twice the way");
        assert_eq!(t.up(&mut v, 0, 1200), [], "a move is not a tap");
        // One speed goes over into the next without a jump, and there is a limit.
        assert!((gain(0.2499) - gain(0.25)).abs() < 0.01 && gain(100.0) == 2.5);
    }

    #[test]
    fn trackpad_long_press_drags() {
        let (mut t, mut v) = setup(Mode::Trackpad);
        t.down(&mut v, 0, 500.0, 300.0, 0);
        assert_eq!(t.tick(&v, 200), []);
        assert_eq!(run(&mut t, &v, 200), (vec![Haptic, Move(100, 100), Button(BTN_LEFT, true)], LONG_MS));
        assert_eq!(t.tick(&v, LONG_MS + 100), [], "once");
        let a = t.moved(&mut v, 0, 540.0, 300.0, 2000);
        assert!(matches!(a[..], [Move(..)]));
        assert_eq!(t.up(&mut v, 0, 2100), [Button(BTN_LEFT, false)]);
    }

    #[test]
    fn direct_taps_and_drags_where_the_finger_is() {
        let (mut t, mut v) = setup(Mode::Direct);
        assert_eq!(t.down(&mut v, 0, 300.0, 200.0, 0), [Move(300, 200)]);
        assert_eq!(t.up(&mut v, 0, 80), [Button(BTN_LEFT, true), Button(BTN_LEFT, false)]);
        t.down(&mut v, 0, 300.0, 200.0, 1000);
        assert_eq!(t.moved(&mut v, 0, 330.0, 200.0, 1050), [Button(BTN_LEFT, true), Move(330, 200)]);
        assert_eq!(t.moved(&mut v, 0, 340.0, 210.0, 1060), [Move(340, 210)]);
        assert_eq!(t.up(&mut v, 0, 1100), [Button(BTN_LEFT, false)]);
    }

    #[test]
    fn direct_double_tap_hits_the_same_place_twice() {
        let (mut t, mut v) = setup(Mode::Direct);
        t.down(&mut v, 0, 300.0, 200.0, 0);
        t.up(&mut v, 0, 80);
        assert_eq!(t.down(&mut v, 0, 306.0, 195.0, 200), [Move(300, 200)]);
        assert_eq!(t.up(&mut v, 0, 260), [Button(BTN_LEFT, true), Button(BTN_LEFT, false)]);
        // Further away, or later, it is another place.
        assert_eq!(t.down(&mut v, 0, 320.0, 200.0, 400), [Move(320, 200)]);
        t.up(&mut v, 0, 450);
        assert_eq!(t.down(&mut v, 0, 322.0, 200.0, 450 + SAME_PLACE_MS), [Move(322, 200)]);
        // So it is after a drag that ended there.
        t.moved(&mut v, 0, 400.0, 200.0, 800);
        t.up(&mut v, 0, 820);
        assert_eq!(t.down(&mut v, 0, 402.0, 200.0, 900), [Move(402, 200)]);
    }

    #[test]
    fn direct_long_press_right_clicks() {
        let (mut t, mut v) = setup(Mode::Direct);
        t.down(&mut v, 0, 300.0, 200.0, 0);
        assert_eq!(t.tick(&v, LONG_MS), [Haptic, Button(BTN_RIGHT, true), Button(BTN_RIGHT, false)]);
        assert_eq!(t.moved(&mut v, 0, 360.0, 200.0, 700), [], "no drag after the right click");
        assert_eq!(t.up(&mut v, 0, 800), []);
    }

    #[test]
    fn two_fingers_tap_scroll_and_pinch() {
        let (mut t, mut v) = setup(Mode::Trackpad);
        t.down(&mut v, 0, 400.0, 200.0, 0);
        // The first finger strays before the second one is down: the pointer is put back.
        t.moved(&mut v, 0, 405.0, 200.0, 10);
        assert_eq!(t.down(&mut v, 1, 500.0, 200.0, 20), [Move(100, 100)]);
        t.up(&mut v, 0, 120);
        assert_eq!(t.up(&mut v, 1, 140), [Move(100, 100), Button(BTN_RIGHT, true), Button(BTN_RIGHT, false)]);

        // Both fingers up by 80 px: the page follows them, up is wheel down (negative).
        t.down(&mut v, 0, 400.0, 300.0, 1000);
        t.down(&mut v, 1, 500.0, 300.0, 1000);
        let mut all = Vec::new();
        for step in 1..=8 {
            let y = 300.0 - 10.0 * step as f32;
            all.extend(both(&mut t, &mut v, (400.0, y), (500.0, y), 1000 + 10 * step));
        }
        assert_eq!(all[0], Move(100, 100), "the wheel is for what is under the pointer");
        assert_eq!(wheel(&all), -(80.0 * 120.0 / (500.0 / 11.0)) as i32);
        assert_eq!(t.up(&mut v, 0, 1080 + STOPPED_MS), []);
        assert_eq!(t.due(1200), None, "the fingers had stopped");
        assert_eq!(t.up(&mut v, 1, 1200), [], "a scroll is not a tap");

        // Spreading the fingers zooms the view, and moves nothing on the remote side.
        let zoom = v.zoom();
        t.down(&mut v, 0, 400.0, 250.0, 2000);
        t.down(&mut v, 1, 500.0, 250.0, 2000);
        assert_eq!(both(&mut t, &mut v, (350.0, 250.0), (550.0, 250.0), 2010), []);
        assert!(v.zoom() > zoom * 1.5, "{}", v.zoom());
        assert_eq!(t.up(&mut v, 0, 2100), []);
        assert_eq!(t.moved(&mut v, 1, 600.0, 300.0, 2110), [], "the finger left after a pinch does nothing");
        assert_eq!(t.up(&mut v, 1, 2120), []);
    }

    #[test]
    fn pinches_and_scrolls_are_told_apart() {
        // How far fingers 100 px apart, side by side, have gone when it is decided.
        let cases = [
            ("side by side", (0.0, 9.0), (0.0, 9.0), Two::Scroll),
            ("one ahead of the other", (2.0, 14.0), (-1.0, 6.0), Two::Scroll),
            ("sideways, closing up a little", (12.0, 0.0), (7.0, 2.0), Two::Scroll),
            ("a quick flick, all in one event", (3.0, 90.0), (-6.0, 70.0), Two::Scroll),
            ("apart", (-9.0, 0.0), (9.0, 0.0), Two::Pinch),
            ("together", (9.0, 2.0), (-9.0, 1.0), Two::Pinch),
            ("only one of them moves", (0.0, 0.0), (18.0, 3.0), Two::Pinch),
            ("apart while they wander", (-14.0, 4.0), (6.0, 5.0), Two::Pinch),
        ];
        for (what, a, b, kind) in cases {
            let (mut t, mut v) = setup(Mode::Trackpad);
            t.down(&mut v, 0, 400.0, 200.0, 0);
            t.down(&mut v, 1, 500.0, 200.0, 5);
            both(&mut t, &mut v, (400.0 + a.0, 200.0 + a.1), (500.0 + b.0, 200.0 + b.1), 20);
            let Gesture::Multi(m) = t.gesture else { panic!("{what}") };
            assert_eq!(m.kind, kind, "{what}");
        }
    }

    #[test]
    fn a_scroll_keeps_to_the_axis_it_began_along() {
        let across = |a: &[Action]| a.iter().any(|a| matches!(a, Wheel { horizontal: true, .. }));
        // To (x, y) first, then on by 40 px both ways.
        for (x, y, up, side) in [(3.0, 12.0, true, false), (12.0, 3.0, false, true), (10.0, 9.0, true, true)] {
            let (mut t, mut v) = setup(Mode::Trackpad);
            t.down(&mut v, 0, 400.0, 200.0, 0);
            t.down(&mut v, 1, 500.0, 200.0, 5);
            let mut a = both(&mut t, &mut v, (400.0 + x, 200.0 + y), (500.0 + x, 200.0 + y), 20);
            a.extend(both(&mut t, &mut v, (440.0 + x, 240.0 + y), (540.0 + x, 240.0 + y), 40));
            assert_eq!((wheel(&a) != 0, across(&a)), (up, side), "{x} {y}: {a:?}");
        }
    }

    #[test]
    fn a_page_keeps_up_with_the_fingers_at_any_zoom() {
        let (mut t, mut v) = setup(Mode::Trackpad);
        v.zoom_at(500.0, 250.0, 2.0);
        t.down(&mut v, 0, 400.0, 300.0, 0);
        t.down(&mut v, 1, 500.0, 300.0, 0);
        let a = both(&mut t, &mut v, (400.0, 209.0), (500.0, 209.0), 10);
        assert_eq!(wheel(&a), -120, "a notch moves the page twice as many pixels of the surface");
    }

    #[test]
    fn a_scroll_let_go_of_while_moving_rolls_on() {
        let (mut t, mut v) = setup(Mode::Trackpad);
        let flick = |t: &mut Touch, v: &mut View, at: u64| {
            t.down(v, 0, 400.0, 300.0, at);
            t.down(v, 1, 500.0, 300.0, at);
            for step in 1..=8 {
                let y = 300.0 - 10.0 * step as f32;
                both(t, v, (400.0, y), (500.0, y), at + 10 * step);
            }
            t.up(v, 0, at + 85);
            t.up(v, 1, at + 90);
        };
        flick(&mut t, &mut v, 0);
        // At 1 px per ms: some 300 px more, ever slower, within about a second.
        let (rolled, end) = run(&mut t, &v, 90);
        assert!((-830..=-700).contains(&wheel(&rolled)), "{}", wheel(&rolled));
        assert!((800..1400).contains(&end), "{end}");
        let steps: Vec<i32> = rolled.iter().map(|a| wheel(&[*a])).collect();
        assert!(steps[0] < steps[steps.len() / 2] && steps.iter().all(|s| *s < 0), "{steps:?}");

        // A touch stops it, and is no click; the next one is.
        flick(&mut t, &mut v, 5000);
        assert!(t.due(5100).is_some());
        assert_eq!(t.down(&mut v, 0, 400.0, 300.0, 5150), []);
        assert_eq!(t.due(5150), None, "no long press either");
        assert_eq!(t.up(&mut v, 0, 5200), []);
        t.down(&mut v, 0, 400.0, 300.0, 5400);
        assert_eq!(t.up(&mut v, 0, 5450).len(), 2);
        // So does the mouse, or losing the touches.
        t.cancel();
        flick(&mut t, &mut v, 9000);
        t.cancel();
        assert_eq!(t.due(9100), None);
    }

    #[test]
    fn three_finger_tap_middle_clicks_and_cancel_releases() {
        let (mut t, mut v) = setup(Mode::Trackpad);
        for i in 0..3 {
            t.down(&mut v, i, 300.0 + 50.0 * i as f32, 200.0, 0);
        }
        t.up(&mut v, 0, 100);
        t.up(&mut v, 1, 100);
        assert_eq!(t.up(&mut v, 2, 110), [Move(100, 100), Button(BTN_MIDDLE, true), Button(BTN_MIDDLE, false)]);

        t.down(&mut v, 0, 300.0, 200.0, 1000);
        t.tick(&v, 1000 + LONG_MS);
        assert_eq!(t.cancel(), [Button(BTN_LEFT, false)]);
        assert_eq!(t.up(&mut v, 0, 2000), []);
    }

    #[test]
    fn lifting_one_of_three_fingers_does_not_jump() {
        let (mut t, mut v) = setup(Mode::Trackpad);
        t.down(&mut v, 0, 100.0, 250.0, 0);
        t.down(&mut v, 1, 900.0, 250.0, 0);
        both(&mut t, &mut v, (100.0, 250.0), (1100.0, 250.0), 10); // a pinch
        t.down(&mut v, 2, 500.0, 250.0, 20);
        // The first finger goes: the pair is now fingers 1 and 2, 600 px apart instead of 1000.
        t.up(&mut v, 0, 50);
        let zoom = v.zoom();
        let mut a = t.moved(&mut v, 1, 1102.0, 250.0, 60);
        a.extend(t.moved(&mut v, 2, 500.0, 250.0, 60));
        assert!(a.is_empty(), "{a:?}");
        assert!((v.zoom() - zoom).abs() < 0.05, "zoom jumped from {zoom} to {}", v.zoom());
    }

    #[test]
    fn pinching_again_after_lifting_a_finger() {
        let (mut t, mut v) = setup(Mode::Trackpad);
        t.down(&mut v, 0, 400.0, 250.0, 0);
        t.down(&mut v, 1, 500.0, 250.0, 0);
        both(&mut t, &mut v, (350.0, 250.0), (550.0, 250.0), 10);
        t.up(&mut v, 1, 100);
        let zoom = v.zoom();
        assert_eq!(t.down(&mut v, 1, 650.0, 250.0, 200), []);
        both(&mut t, &mut v, (350.0, 250.0), (800.0, 250.0), 210);
        assert!(v.zoom() > zoom, "the second pinch zoomed: {} -> {}", zoom, v.zoom());
        t.up(&mut v, 0, 300);
        assert_eq!(t.up(&mut v, 1, 300), [], "no right click after a pinch");
    }

    #[test]
    fn second_finger_ends_a_drag() {
        let (mut t, mut v) = setup(Mode::Direct);
        t.down(&mut v, 0, 300.0, 200.0, 0);
        t.moved(&mut v, 0, 340.0, 200.0, 50);
        assert_eq!(t.down(&mut v, 1, 500.0, 200.0, 60), [Button(BTN_LEFT, false)]);
        t.up(&mut v, 0, 100);
        assert_eq!(t.up(&mut v, 1, 110), [], "nor is what comes after it a tap");
    }
}
