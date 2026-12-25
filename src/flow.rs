//! Flow control: how many frames may be on their way to the viewer (`Flow`), how much file data
//! either way (`Bulk`), and how much of it may wait for the disk (`Backlog`).
//!
//! The viewer acknowledges a frame once it has decoded it. `MIN_FRAMES` may always be on their
//! way: one can then follow while the one before it is still being decoded. Where the way is
//! long (a mobile network, a relay) those two would mean a few frames a second, and a key press
//! whose echo waits for an acknowledgement, so there more may follow: as many as fit on the
//! way. More than that would only queue up somewhere, and every later picture behind them.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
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

/// How much longer than on the empty link file data may take because of what went before it, and
/// so how much longer a key press or a picture behind it takes (seconds). Less would leave links
/// unused whose times vary, as those of radio links do.
const WAIT: f64 = 0.03;
/// How much of what fits on the empty link may still be on its way when the next message is to
/// measure how long one takes there: the queue is gone then, and little of the link unused.
const MEASURE_AT: f64 = 0.75;
/// How often it is measured each time, of which the least counts.
const MEASURE: u8 = 3;
/// How many messages' average counts, where times vary.
const AVERAGE: f64 = 16.0;
/// How long (seconds) messages may take too long with little on its way, before that counts as
/// what the link takes now, not as a queue: the way got longer, or its times vary a lot.
const STUCK: f64 = 0.25;
/// Little: a few messages of the smallest kind.
const LITTLE: usize = 4 * MIN_CHUNK;
/// File data on its way at most, in bytes.
const MAX_BULK: usize = 16 << 20;
/// Bytes of file data in one message: small ones where the link takes its time for each...
const MIN_CHUNK: usize = 16 << 10;
/// ...and large ones, which cost less, where it does not.
const MAX_CHUNK: usize = 256 << 10;
/// The same to a peer that does not say how far it got with them: a few milliseconds' worth on a
/// typical link.
pub const PLAIN_CHUNK: usize = 64 << 10;

struct Chunk {
    at: Instant,
    bytes: usize,
    /// All bytes that were on their way with it, its own included.
    with: usize,
    /// It went out when there was no queue.
    measures: bool,
}

/// How much file data may be on its way: what the network and the systems' buffers take without
/// limit can be seconds' worth, and everything sent behind it, input above all, waits as long.
/// The other side says how many messages it is done with (`FileTaken`).
pub struct Bulk {
    /// The messages it is not known to be done with, oldest first, and their bytes.
    sent: VecDeque<Chunk>,
    bytes: usize,
    /// Messages sent so far (wraps around).
    count: u32,
    /// Bytes that may be on their way.
    room: usize,
    /// What a message takes on the empty link: measured at `since`, or less if the average of
    /// later ones was less.
    empty: f64,
    since: Instant,
    /// The next message waits until there is no queue, to measure `empty` anew: a measurement
    /// with the queue there is would allow for a longer one, and the next for a longer one yet.
    measure: bool,
    /// How often that is still to be done this time, and the least so far: a picture may be in
    /// the way of one measurement.
    tries: u8,
    best: f64,
    /// What the latest messages took, on average.
    usual: f64,
    /// The most bytes per second that got there since the last measurement.
    fastest: f64,
    /// Since when messages take too long with little on its way.
    stuck: Option<Instant>,
}

impl Bulk {
    pub fn new(now: Instant) -> Bulk {
        Bulk {
            sent: VecDeque::new(),
            bytes: 0,
            count: 0,
            room: 0,
            empty: f64::INFINITY,
            since: now,
            measure: true,
            tries: 1,
            best: f64::INFINITY,
            usual: f64::INFINITY,
            fastest: 0.0,
            stuck: None,
        }
    }

    /// Whether the next message, as large as the one before, may go out. Two always may: the
    /// other side has one to work on while the next is on its way.
    pub fn clear(&self) -> bool {
        let bytes = self.bytes + self.sent.back().map_or(0, |c| c.bytes);
        if self.measure {
            // `room` is what gets there in `empty` and `WAIT`.
            let fits = self.room as f64 * self.empty / (self.empty + WAIT);
            return self.sent.is_empty() || bytes as f64 <= fits * MEASURE_AT;
        }
        self.sent.len() < 2 || bytes <= self.room
    }

    /// How much file data the next message should carry.
    pub fn chunk(&self) -> usize {
        (self.room / 16).clamp(MIN_CHUNK, MAX_CHUNK)
    }

    /// A message of `bytes` goes out.
    pub fn sent(&mut self, bytes: usize, now: Instant) {
        self.bytes += bytes;
        self.count = self.count.wrapping_add(1);
        let measures = std::mem::take(&mut self.measure);
        self.sent.push_back(Chunk { at: now, bytes, with: self.bytes, measures });
    }

    /// The other side is done with the first `count` messages. A count that says nothing new, or
    /// of messages never sent, changes nothing.
    pub fn taken(&mut self, count: u32, now: Instant) {
        let left = self.count.wrapping_sub(count) as usize;
        let Some(n) = self.sent.len().checked_sub(left).filter(|n| *n > 0) else { return };
        let measured = self.sent.range(..n).any(|c| c.measures);
        let Some(last) = self.sent.drain(..n).inspect(|c| self.bytes -= c.bytes).last() else { return };
        let took = secs(last.at, now).max(1e-6);
        self.usual = if self.usual.is_finite() { self.usual + (took - self.usual) / AVERAGE } else { took };
        if measured {
            self.best = self.best.min(took);
            self.tries -= 1;
            self.measure = self.tries > 0;
            if !self.measure {
                self.empty = std::mem::replace(&mut self.best, f64::INFINITY);
                (self.since, self.fastest) = (now, 0.0);
            }
        } else if self.tries == 0 && secs(self.since, now) > PERIOD {
            (self.tries, self.measure) = (MEASURE, true);
        }
        self.empty = self.empty.min(self.usual);
        self.fastest = self.fastest.max(last.with as f64 / took);
        // How much of the time the messages ahead of this one explain, which are all the queue
        // that file data makes: the rest is the way.
        let ahead = (last.with - last.bytes) as f64 / self.fastest;
        if last.with > LITTLE {
            self.stuck = None;
        } else if took - ahead > self.empty + WAIT
            && secs(*self.stuck.get_or_insert(now), now) > STUCK
        {
            self.empty = self.empty.max(self.usual - ahead);
            self.stuck = None;
        }
        // As much as was on its way with this one took `took` to get there: at the same pace,
        // `more` times as much does within the time allowed.
        let more = (self.empty + WAIT) / took;
        let mut room = last.with as f64 * more.min(2.0);
        if more > 1.0 {
            // The link may well be faster than it was used so far.
            room = room.max(last.with as f64 * 1.25).max((last.with + last.bytes) as f64);
        }
        self.room = (room as usize).min(MAX_BULK);
    }
}

/// Bytes of messages about files that may wait for the disk (`Backlog`): a peer that counts what
/// is on its way (`Bulk`) never has more there. The data of any other waits in the network.
const MAX_BACKLOG: usize = 2 * MAX_BULK;
/// What a message counts besides its data: with small files most of it is that.
const PER_MESSAGE: usize = 512;

/// Messages about files between the thread that reads them off the network and the one that sees
/// to the files: a disk that takes its time, above all to have a finished file on it for good,
/// must not hold up what comes behind.
pub struct Backlog<T> {
    waiting: Mutex<Waiting<T>>,
    /// A message came or went, or it is over.
    changed: Condvar,
}

struct Waiting<T> {
    messages: VecDeque<(T, usize)>,
    bytes: usize,
    closed: bool,
}

impl<T> Default for Backlog<T> {
    fn default() -> Self {
        Backlog { waiting: Mutex::new(Waiting { messages: VecDeque::new(), bytes: 0, closed: false }), changed: Condvar::new() }
    }
}

impl<T> Backlog<T> {
    /// Once `until` holds.
    fn wait(&self, until: impl Fn(&Waiting<T>) -> bool) -> MutexGuard<'_, Waiting<T>> {
        let w = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
        self.changed.wait_while(w, |w| !until(w)).unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds a message with `data` bytes of data as soon as there is room for it. False: nobody
    /// takes them any more.
    pub fn put(&self, m: T, data: usize) -> bool {
        let bytes = data + PER_MESSAGE;
        let mut w = self.wait(|w| w.closed || w.messages.is_empty() || w.bytes + bytes <= MAX_BACKLOG);
        if !w.closed {
            w.messages.push_back((m, bytes));
            w.bytes += bytes;
            self.changed.notify_all();
        }
        !w.closed
    }

    /// The next message, as soon as there is one. `None`: that was the last.
    pub fn take(&self) -> Option<T> {
        let mut w = self.wait(|w| w.closed || !w.messages.is_empty());
        let (m, bytes) = w.messages.pop_front()?;
        w.bytes -= bytes;
        self.changed.notify_all();
        Some(m)
    }

    /// No more is added. What is there can still be taken.
    pub fn close(&self) {
        self.wait(|_| true).closed = true;
        self.changed.notify_all();
    }
}

/// Closes a backlog with whatever ends on one side of it, a panic included: the other side does
/// not wait for ever.
pub struct Closes<'a, T>(pub &'a Backlog<T>);

impl<T> Drop for Closes<'_, T> {
    fn drop(&mut self) {
        self.0.close();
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

    /// File data for `secs` seconds over a link of `mbit` Mbit/s, the last ten seconds of which
    /// count: the share of the link used, and how many ms longer than on the empty link anything
    /// behind the data takes, on average and at worst. A message takes `rtt(ms, random)` ms there
    /// and back besides its time on the link.
    fn bulk(mbit: u64, secs: u32, rtt: impl Fn(u32, u32) -> u32) -> (f64, u32, u32) {
        let t0 = Instant::now();
        let mut b = Bulk::new(t0);
        let mut acks: VecDeque<(Instant, u32, u64)> = VecDeque::new();
        let (mut free, mut seed, mut arrived, mut total, mut worst) = (t0, 1u32, 0, 0, 0);
        let (ticks, from) = (secs * 10_000, (secs - 10) * 10_000);
        for i in 0..ticks {
            let now = t0 + i * MS / 10;
            while acks.front().is_some_and(|a| a.0 <= now) {
                let (_, count, len) = acks.pop_front().unwrap();
                b.taken(count, now);
                arrived += if i >= from { len } else { 0 };
            }
            while b.clear() {
                let len = b.chunk();
                b.sent(len, now);
                free = free.max(now) + Duration::from_nanos(len as u64 * 8000 / mbit);
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let due = free + rtt(i / 10, seed >> 16) * MS;
                acks.push_back((acks.back().map_or(due, |a| a.0.max(due)), b.count, len as u64));
            }
            if i >= from {
                let queue = free.saturating_duration_since(now).as_micros() as u64;
                (total, worst) = (total + queue, worst.max(queue));
            }
        }
        ((arrived * 8) as f64 / (mbit * 10_000_000) as f64, (total / 100_000_000) as u32, (worst / 1000) as u32)
    }

    #[test]
    fn file_data_leaves_the_link_free_for_what_comes_behind() {
        for ((mbit, rtt, jitter), least, wait, worst) in [
            ((1, 60, 0), 0.95, 140, 270), // two messages, whatever they take
            ((5, 30, 0), 0.95, 50, 80),
            ((10, 30, 0), 0.95, 40, 70),
            ((10, 30, 20), 0.9, 45, 110),
            ((50, 20, 0), 0.95, 40, 50),
            ((50, 20, 20), 0.95, 40, 80),
            ((100, 100, 0), 0.95, 45, 110),
            ((1000, 1, 0), 0.95, 40, 45),
            ((1000, 3, 10), 0.95, 40, 60),
        ] {
            // However long the transfer: what is measured must not be the queue it makes itself.
            for secs in [15, 120] {
                let r = bulk(mbit, secs, |_, r| rtt + r % (jitter + 1));
                assert!(r.0 > least && r.1 <= wait && r.2 <= worst, "{:?}, {secs} s: {r:?}", (mbit, rtt, jitter));
            }
        }
    }

    #[test]
    fn file_data_uses_links_whose_times_vary() {
        // More than `WAIT`, which looks like a queue.
        for ((mbit, rtt, jitter), least) in [((10, 30, 40), 0.7), ((100, 5, 60), 0.4), ((100, 100, 40), 0.5)] {
            let r = bulk(mbit, 30, |_, r| rtt + r % (jitter + 1));
            assert!(r.0 > least && r.1 <= 45, "{:?}: {r:?}", (mbit, rtt, jitter));
        }
        // Nine of ten messages wait for a radio that sleeps: what the tenth takes is no measure.
        let r = bulk(20, 30, |_, r| if r % 10 == 0 { 40 } else { 100 });
        assert!(r.0 > 0.8 && r.1 <= 45, "{r:?}");
    }

    #[test]
    fn a_longer_route_slows_file_data_only_for_a_moment() {
        // From the 11th second on, the first of those that count.
        for (mbit, rtt, more) in [(50, 20, 40), (100, 5, 40), (300, 5, 100)] {
            let r = bulk(mbit, 20, |ms, _| if ms < 10_000 { rtt } else { rtt + more });
            assert!(r.0 > 0.7 && r.1 <= 45, "{mbit} Mbit/s, {rtt} ms and {more} more: {r:?}");
        }
        // A shorter one leaves no queue behind for long either.
        let r = bulk(50, 30, |ms, _| if ms < 10_000 { 120 } else { 20 });
        assert!(r.0 > 0.95 && r.1 <= 45, "{r:?}");
    }

    #[test]
    fn a_backlog_takes_all_a_peer_has_on_its_way() {
        // Even if that is many small files: a message about each before and after its data.
        let (b, small) = (Backlog::default(), 2048);
        for _ in 0..MAX_BULK / small {
            assert!([0, small, 0].into_iter().all(|data| b.put(data, data)));
        }
        std::thread::scope(|s| {
            let more = s.spawn(|| b.put(MAX_BACKLOG, MAX_BACKLOG) && b.put(1, 1));
            // Beyond that there has to be room, or nothing else waiting.
            for _ in 0..MAX_BULK / small {
                assert_eq!([b.take(), b.take(), b.take()], [Some(0), Some(small), Some(0)]);
            }
            assert_eq!((b.take(), b.take()), (Some(MAX_BACKLOG), Some(1)));
            assert!(more.join().unwrap());
        });
        assert_eq!(b.waiting.lock().unwrap().bytes, 0);
        // What came before the end is not lost, and nobody waits any more after it.
        assert!(b.put(2, 0));
        drop(Closes(&b));
        assert!(!b.put(3, 0));
        assert_eq!((b.take(), b.take()), (Some(2), None));
    }

    #[test]
    fn a_wrong_count_of_file_messages_changes_nothing() {
        let t0 = Instant::now();
        let mut b = Bulk::new(t0);
        b.count = u32::MAX - 1;
        b.taken(0, t0);
        for _ in 0..2 {
            assert!(b.clear());
            b.sent(1000, t0);
        }
        // The first says nothing new, the others lie.
        for count in [u32::MAX - 1, 1, 7, u32::MAX - 9] {
            b.taken(count, t0 + 5 * MS);
            assert_eq!((b.sent.len(), b.bytes, b.clear()), (2, 2000, false), "{count}");
        }
        b.taken(u32::MAX, t0 + 5 * MS);
        assert_eq!((b.sent.len(), b.bytes, b.clear()), (1, 1000, true));
        b.taken(0, t0 + 6 * MS);
        assert_eq!((b.sent.len(), b.bytes), (0, 0));
    }
}
