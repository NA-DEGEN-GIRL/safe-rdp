//! Flow control: how many frames may be on their way to the viewer.
//!
//! The viewer acknowledges a frame once it has decoded it. `MIN_FRAMES` may always be on their
//! way: one can then follow while the one before it is still being decoded. Where the way is
//! long (a mobile network, a relay) those two would mean a few frames a second, and a key press
//! whose echo waits for an acknowledgement, so there more may follow: as many as fit on the
//! way. More than that would only queue up somewhere, and every later picture behind them.

use std::collections::VecDeque;
use std::time::Instant;

/// Frames that may be unacknowledged on any link.
pub const MIN_FRAMES: usize = 2;
/// Frames that may be unacknowledged at most.
pub const MAX_FRAMES: usize = 12;
/// Bytes that may be on their way in more than `MIN_FRAMES` frames however little is known of
/// the link: what a slow one takes 50 ms for.
const MIN_ROOM: f64 = 32768.0;
/// An acknowledgement this much later than a frame of its size needs on the empty link (or a
/// quarter of that time, if longer) means that frames queue up.
const LATE: f64 = 0.02;
/// How much more may be on its way than fits there as far as is known: the pace seen is only
/// that of the frames sent so far, and it takes more of them to see that the link is quicker.
const GAIN: f64 = 1.25;
/// What was seen of the link counts for one to two of these: a route can change.
const PERIOD: f64 = 10.0;

struct Frame {
    id: u32,
    at: Instant,
    bytes: usize,
}

/// What a period's acknowledgements said about the link (seconds, seconds per byte).
#[derive(Clone, Copy)]
struct Seen {
    /// The quickest frame: from its sending to its acknowledgement, and its bytes.
    quickest: (f64, f64),
    /// The least time per byte between two frames that were on their way together: the pace of
    /// the link (or of the viewer), or as close to it as the frames sent came.
    pace: f64,
}

const NOTHING: Seen = Seen { quickest: (f64::INFINITY, 0.0), pace: f64::INFINITY };

pub struct Flow {
    /// Unacknowledged frames, oldest first.
    sent: VecDeque<Frame>,
    /// The latest frame acknowledged: when it went out, and when that was.
    last: Option<(Instant, Instant)>,
    /// The latest acknowledgement came late.
    late: bool,
    /// This period, which began at `since`, and the one before.
    seen: (Seen, Seen),
    since: Instant,
}

fn secs(from: Instant, to: Instant) -> f64 {
    to.saturating_duration_since(from).as_secs_f64()
}

impl Flow {
    pub fn new(now: Instant) -> Flow {
        Flow { sent: VecDeque::new(), last: None, late: false, seen: (NOTHING, NOTHING), since: now }
    }

    /// Frame `id` of `bytes` goes out. Told before it does: its acknowledgement may be back
    /// before the last of it is handed to the network.
    pub fn sent(&mut self, id: u32, bytes: usize, now: Instant) {
        self.sent.push_back(Frame { id, at: now, bytes });
    }

    /// The viewer acknowledged frame `id`, and with it those before. One that is not on its way
    /// (never sent, or acknowledged before) says nothing.
    pub fn acked(&mut self, id: u32, now: Instant) {
        let Some(i) = self.sent.iter().position(|f| f.id == id) else { return };
        let at = self.sent[i].at;
        let bytes = self.sent.drain(..=i).map(|f| f.bytes).sum::<usize>().max(1) as f64;
        if secs(self.since, now) > PERIOD {
            self.seen = (NOTHING, self.seen.0);
            self.since = now;
        }
        if let Some((sent, acked)) = self.last
            && at < acked
        {
            // Not less than they were sent apart: acknowledgements can catch up on each other.
            let apart = secs(acked, now).max(secs(sent, at));
            self.seen.0.pace = self.seen.0.pace.min(apart / bytes);
        }
        let took = secs(at, now);
        if took < self.seen.0.quickest.0 {
            self.seen.0.quickest = (took, bytes);
        }
        let (way, pace) = self.link();
        self.late = took > way + bytes * pace + LATE.max(way / 4.0);
        self.last = Some((at, now));
    }

    /// How long a frame of no size would take there and back, and the link's time per byte.
    fn link(&self) -> (f64, f64) {
        let (a, b) = self.seen;
        let pace = a.pace.min(b.pace);
        let (took, bytes) = if a.quickest.0 <= b.quickest.0 { a.quickest } else { b.quickest };
        ((took - bytes * pace).max(0.0), pace)
    }

    /// Whether the next frame may go out.
    pub fn clear(&self) -> bool {
        let n = self.sent.len();
        if !(MIN_FRAMES..MAX_FRAMES).contains(&n) {
            return n < MIN_FRAMES;
        }
        let (way, pace) = self.link();
        let bytes = self.sent.iter().map(|f| f.bytes).sum::<usize>() as f64;
        !self.late && bytes < (way / pace * GAIN).max(MIN_ROOM)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const MS: Duration = Duration::from_millis(1);

    /// What came of a simulated session.
    #[derive(Debug)]
    struct Run {
        /// Frames sent per second.
        fps: usize,
        /// Milliseconds from a frame's sending to its acknowledgement: on average, and at worst.
        mean: u32,
        worst: u32,
    }

    /// Twenty seconds of a picture that changes all the time, 60 times a second at most, over a
    /// link of `mbit` Mbit/s and `rtt` ms (decoding included) plus up to `jitter` ms; frame i is
    /// `size(i)` bytes. `limit`: frames in flight, in place of `Flow`'s own rule. The first
    /// second is not counted.
    fn run((mbit, rtt, jitter): (u64, u32, u32), limit: Option<usize>, size: impl Fn(u32) -> usize) -> Run {
        let t0 = Instant::now();
        let mut flow = Flow::new(t0);
        let mut acks: VecDeque<(Instant, u32, Instant)> = VecDeque::new();
        let (mut free, mut next, mut id, mut seed) = (t0, t0, 0u32, 1u32);
        let (mut frames, mut acked, mut total, mut worst) = (0, 0, 0, 0);
        for ms in 0..20_000 {
            let now = t0 + ms * MS;
            while acks.front().is_some_and(|a| a.0 <= now) {
                let (_, id, at) = acks.pop_front().unwrap();
                flow.acked(id, now);
                if ms > 1000 {
                    let took = (now - at).as_millis() as u32;
                    (acked, total, worst) = (acked + 1, total + took, worst.max(took));
                }
            }
            let clear = match limit {
                None => flow.clear(),
                Some(n) => flow.sent.len() < n,
            };
            if now < next || !clear {
                continue;
            }
            id = id.wrapping_add(1);
            let bytes = size(id);
            flow.sent(id, bytes, now);
            free = free.max(now) + Duration::from_micros(bytes as u64 * 8 / mbit);
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let due = free + (rtt + (seed >> 16) % (jitter + 1)) * MS;
            // In order, as one connection delivers them.
            acks.push_back((acks.back().map_or(due, |a| a.0.max(due)), id, now));
            next = now + 16 * MS;
            frames += (ms > 1000) as usize;
        }
        Run { fps: frames / 19, mean: total / acked, worst }
    }

    #[test]
    fn a_long_way_does_not_mean_few_frames() {
        // Scrolling, 30 KiB a frame: each arrives as soon as it would alone.
        for (rtt, jitter, fps) in [(2, 0, 60), (30, 0, 60), (60, 0, 60), (60, 20, 50), (100, 0, 60), (100, 30, 45), (150, 40, 50)] {
            let r = run((100, rtt, jitter), None, |_| 30 << 10);
            assert!(r.fps >= fps && r.worst <= rtt + jitter + 4, "{rtt} ms, up to {jitter} more: {r:?}");
        }
        // As it would be with two frames in flight.
        assert!(run((100, 100, 0), Some(2), |_| 30 << 10).fps < 20);
        // Small frames, as typing makes, on a slow link.
        let r = run((5, 120, 0), None, |_| 1500);
        assert!(r.fps >= 60 && r.worst < 125, "{r:?}");
    }

    #[test]
    fn a_slow_link_is_not_filled_up() {
        // Pictures that take the link 80 to 500 ms each: as soon there as with two in flight.
        for (link, kib) in [((10, 40, 0), 100), ((10, 40, 20), 100), ((10, 40, 0), 300), ((20, 100, 0), 200), ((5, 30, 0), 300)] {
            let (r, two) = (run(link, None, |_| kib << 10), run(link, Some(2), |_| kib << 10));
            assert!(r.worst <= two.worst && r.mean <= two.mean && r.fps >= two.fps, "{link:?}, {kib} KiB: {r:?}, {two:?}");
        }
        // Small ones and now and then a series of large ones, which must not queue up behind
        // each other because the small ones did not.
        let mixed = |i: u32| if i % 100 < 80 { 20 << 10 } else { 400 << 10 };
        for link in [(30, 80, 0), (30, 80, 20), (100, 40, 10), (10, 60, 10)] {
            let (r, two) = (run(link, None, mixed), run(link, Some(2), mixed));
            assert!(r.worst <= two.worst && r.fps > two.fps, "{link:?}: {r:?}, {two:?}");
        }
    }

    #[test]
    fn acknowledgements_count_once_and_in_any_order() {
        let t0 = Instant::now();
        let mut f = Flow::new(t0);
        // Nothing sent yet: an acknowledgement means nothing.
        f.acked(1, t0);
        assert!(f.clear() && f.last.is_none());
        // Frame numbers wrap around.
        for id in [u32::MAX, 0, 1] {
            f.sent(id, 100 << 10, t0);
        }
        assert!(!f.clear());
        // Not sent yet, or long gone: it neither frees nor blocks anything.
        for id in [2, 1000, u32::MAX - 1] {
            f.acked(id, t0 + MS);
            assert_eq!(f.sent.len(), 3, "{id}");
        }
        // The latest one covers those before; an older one arriving late changes nothing.
        f.acked(0, t0 + 5 * MS);
        assert_eq!(f.sent.len(), 1);
        f.acked(u32::MAX, t0 + 6 * MS);
        assert_eq!(f.sent.len(), 1);
        assert!(f.clear());
        f.acked(1, t0 + 6 * MS);
        assert!(f.sent.is_empty());
    }

    #[test]
    fn without_acknowledgements_frames_stop() {
        let t0 = Instant::now();
        let mut f = Flow::new(t0);
        let mut id = 0;
        while f.clear() {
            id += 1;
            f.sent(id, 10, t0);
        }
        assert_eq!(id as usize, MAX_FRAMES);
        // Large ones stop at once.
        let mut f = Flow::new(t0);
        f.sent(1, MIN_ROOM as usize, t0);
        assert!(f.clear());
        f.sent(2, 1, t0);
        assert!(!f.clear());
    }

    #[test]
    fn a_longer_route_is_a_queue_only_for_a_while() {
        let t0 = Instant::now();
        let mut f = Flow::new(t0);
        let (mut now, mut id) = (t0, 1);
        f.sent(1, 1000, t0);
        // Two frames always on their way, each acknowledged `step` ms after the one before.
        let mut late = |step: u32| {
            f.sent(id + 1, 1000, now);
            now += step * MS;
            f.acked(id, now);
            id += 1;
            f.late
        };
        assert!((0..100).all(|_| !late(5)));
        // The route got 60 ms longer: taken for a queue at first, but not for ever.
        late(35);
        assert!((0..250).all(|_| late(35)));
        assert!((0..350).any(|_| !late(35)));
        assert!((0..350).all(|_| !late(35)));
    }
}
