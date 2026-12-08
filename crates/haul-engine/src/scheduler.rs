use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use haul_types::{ByteRange, Rate};

use crate::meter::Meter;

mod focus;

pub type ConnId = u32;

/// Tunables for splitting and culling.
#[derive(Debug, Clone)]
pub struct Policy {
    /// Never split work into pieces smaller than this.
    pub min_split: u64,
    /// A warm connection below `cull_ratio` × median speed is a cull candidate.
    pub cull_ratio: f64,
    /// How long a connection must stay slow before it's culled.
    pub cull_after: Duration,
    /// A takeover must leave the fast connection at least this much transfer time.
    pub cull_min_gain: Duration,
    /// A warm connection below `trickle_ratio` × median speed for `trickle_after` is dropped
    /// even if no other connection is free to take over; its range goes back to the pool.
    pub trickle_ratio: f64,
    pub trickle_after: Duration,
    /// A piece too small to split whose owner needs longer than this to finish is also fetched
    /// by a free, faster connection; the first to reach its end wins.
    pub endgame_after: Duration,
    pub warm_bytes: u64,
    pub warm_after: Duration,
    /// Each request covers about this much transfer at the connection's speed, within
    /// `[request_min, request_max]`. Bounded requests let work be split without cutting a
    /// response short, so connections survive and stay warm.
    pub request_time: Duration,
    pub request_min: u64,
    pub request_max: u64,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            min_split: 1 << 20,
            cull_ratio: 0.35,
            cull_after: Duration::from_secs(3),
            cull_min_gain: Duration::from_secs(2),
            trickle_ratio: 0.1,
            trickle_after: Duration::from_secs(8),
            endgame_after: Duration::from_secs(1),
            warm_bytes: 256 << 10,
            warm_after: Duration::from_secs(1),
            request_time: Duration::from_secs(3),
            request_min: 4 << 20,
            request_max: 256 << 20,
        }
    }
}

/// What a connection may keep from bytes it just received.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grant {
    pub offset: u64,
    pub len: usize,
    /// The connection's work is done or was taken away: stop reading.
    pub stop: bool,
}

/// Snapshot of one piece of work, for progress views.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentView {
    pub start: u64,
    pub cursor: u64,
    pub end: u64,
    pub owner: Option<ConnId>,
    /// What the owner is delivering.
    pub rate: Rate,
    /// A second connection racing the owner for this piece's tail (endgame).
    pub helper: Option<ConnId>,
}

/// A connection the scheduler dropped for being slow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cull {
    pub conn: ConnId,
    pub rate: Rate,
    /// Median speed of the warm connections at the time.
    pub median: Rate,
    pub at: Instant,
}

/// Culls remembered for display.
const CULLS_KEPT: usize = 8;

#[derive(Debug)]
struct Segment {
    start: u64,
    cursor: u64,
    end: u64,
    owner: Option<ConnId>,
    /// End of the owner's in-flight request.
    requested: u64,
    helper: Option<Helper>,
}

/// A connection fetching `[start, segment end)` of someone else's segment.
#[derive(Debug, Clone, Copy)]
struct Helper {
    id: ConnId,
    start: u64,
    cursor: u64,
}

impl Segment {
    fn remaining(&self) -> u64 {
        self.end - self.cursor
    }

    fn rest(&self) -> Option<ByteRange> {
        ByteRange::new(self.cursor, self.end)
    }
}

#[derive(Debug)]
struct Conn {
    meter: Meter,
    segment: Option<usize>,
    slow_since: Option<Instant>,
    trickle_since: Option<Instant>,
    retired: bool,
    /// Moved to a streaming reader: drop the response in flight, then fetch the new segment.
    redirected: bool,
}

/// Splits a file's outstanding bytes across connections.
///
/// A connection that runs out of work first takes unowned work, then the whole remainder of a
/// persistently slow connection (which is retired), then half of the largest remaining piece,
/// and finally races a slow owner for a piece too small to split.
#[derive(Debug)]
pub struct Scheduler {
    segments: Vec<Segment>,
    conns: HashMap<ConnId, Conn>,
    policy: Policy,
    received: u64,
    culls: Vec<Cull>,
    /// Median warm speed at the last tick.
    median: Option<Rate>,
    /// Where a reader streaming the file is.
    focus: Option<u64>,
}

impl Scheduler {
    pub fn new(work: impl IntoIterator<Item = ByteRange>, policy: Policy) -> Self {
        let mut s = Self {
            segments: Vec::new(),
            conns: HashMap::new(),
            policy,
            received: 0,
            culls: Vec::new(),
            median: None,
            focus: None,
        };
        work.into_iter().for_each(|r| s.add_work(r));
        s
    }

    /// Adds bytes to fetch (again), e.g. a piece that failed verification.
    pub fn add_work(&mut self, range: ByteRange) {
        if !range.is_empty() {
            self.segments.push(Segment {
                start: range.start(),
                cursor: range.start(),
                end: range.end(),
                owner: None,
                requested: range.start(),
                helper: None,
            });
        }
    }

    pub fn join(&mut self, id: ConnId, now: Instant) {
        self.conns.entry(id).or_insert_with(|| Conn {
            meter: Meter::new(now),
            segment: None,
            slow_since: None,
            trickle_since: None,
            retired: false,
            redirected: false,
        });
    }

    /// Next range for `id` to fetch, or `None` if it should close.
    pub fn assign(&mut self, id: ConnId, now: Instant) -> Option<ByteRange> {
        self.join(id, now);
        if self.conns[&id].retired {
            return None;
        }
        if let Some(range) = self.keep_helping(id) {
            return Some(range);
        }
        let own = self.conns[&id].segment.filter(|&i| {
            let s = &self.segments[i];
            s.owner == Some(id) && s.remaining() > 0
        });
        let Some(seg) = own
            .or_else(|| self.take_unowned(id))
            .or_else(|| self.take_from_slow(id, now))
            .or_else(|| self.steal(id))
        else {
            let seg = self.join_tail(id, now);
            self.conns.get_mut(&id)?.segment = seg;
            return self.keep_helping(id);
        };
        let conn = self.conns.get_mut(&id)?;
        conn.segment = Some(seg);
        conn.redirected = false;
        let window = self.request_len(id);
        let s = &mut self.segments[seg];
        s.requested = s.end.min(s.cursor.saturating_add(window));
        ByteRange::new(s.cursor, s.requested)
    }

    pub fn advance(&mut self, id: ConnId, len: usize, now: Instant) -> Grant {
        const STOP: Grant = Grant { offset: 0, len: 0, stop: true };
        let Some(conn) = self.conns.get_mut(&id) else { return STOP };
        if std::mem::take(&mut conn.redirected) {
            return STOP;
        }
        let Some(seg) = conn.segment.map(|i| &mut self.segments[i]) else { return STOP };
        let (offset, allowed, stop) = if seg.owner == Some(id) {
            let allowed = seg.remaining().min(len as u64);
            let offset = seg.cursor;
            seg.cursor += allowed;
            (offset, allowed, seg.remaining() == 0)
        } else if let Some(h) = seg.helper.as_mut().filter(|h| h.id == id) {
            let allowed = (seg.end - h.cursor).min(len as u64);
            let offset = h.cursor;
            h.cursor += allowed;
            let won = h.cursor == seg.end;
            if won {
                tracing::debug!(helper = id, owner = ?seg.owner, "endgame: helper finished first");
                seg.cursor = seg.end;
            }
            (offset, allowed, won)
        } else {
            conn.segment = None;
            return STOP;
        };
        if stop {
            // The other connection on this piece, if any, is told to stop on its next read.
            seg.owner = None;
            seg.helper = None;
            conn.segment = None;
        }
        conn.meter.record(allowed, now);
        self.received += allowed;
        Grant { offset, len: usize::try_from(allowed).unwrap_or(len), stop }
    }

    /// The connection is gone; its work returns to the pool.
    pub fn release(&mut self, id: ConnId) {
        if let Some(seg) = self.conns.remove(&id).and_then(|c| c.segment) {
            self.disown(seg, id);
        }
    }

    /// Stops the slowest connection; its work returns to the pool.
    pub fn retire_slowest(&mut self) -> Option<ConnId> {
        let (&id, _) = self.conns.iter().filter(|(_, c)| !c.retired).min_by_key(|(_, c)| c.meter.rate())?;
        self.retire(id);
        Some(id)
    }

    pub fn tick(&mut self, now: Instant) {
        let warm: Vec<Rate> = self
            .conns
            .values_mut()
            .filter_map(|c| {
                c.meter.fold(now);
                (!c.retired && is_warm(c, &self.policy, now)).then(|| c.meter.rate())
            })
            .collect();
        self.median = None;
        let Some(median) = median(warm) else { return };
        let slow = scale(median, self.policy.cull_ratio);
        let trickle = scale(median, self.policy.trickle_ratio);
        for c in self.conns.values_mut() {
            let warm = !c.retired && is_warm(c, &self.policy, now);
            let since = |below: bool, at: Option<Instant>| if below { at.or(Some(now)) } else { None };
            c.slow_since = since(warm && c.meter.rate() < slow, c.slow_since);
            c.trickle_since = since(warm && c.meter.rate() < trickle, c.trickle_since);
        }
        self.median = Some(median);
    }

    pub fn received(&self) -> u64 {
        self.received
    }

    pub fn remaining(&self) -> u64 {
        self.segments.iter().map(Segment::remaining).sum()
    }

    pub fn is_complete(&self) -> bool {
        self.remaining() == 0
    }

    /// Every active connection is past slow start.
    pub fn all_warm(&self, now: Instant) -> bool {
        self.conns.values().filter(|c| !c.retired).all(|c| is_warm(c, &self.policy, now))
    }

    /// Connections that may still take work.
    pub fn active(&self) -> usize {
        self.conns.values().filter(|c| !c.retired).count()
    }

    pub fn rate(&self) -> Rate {
        Rate(self.conns.values().map(|c| c.meter.rate().0).sum())
    }

    /// Whether another connection would find work.
    pub fn has_spare_work(&self) -> bool {
        self.segments.iter().any(|s| {
            s.remaining() > 0 && (s.owner.is_none() || s.remaining() / 2 >= self.policy.min_split.max(1))
        })
    }

    pub fn segments(&self) -> Vec<SegmentView> {
        self.segments
            .iter()
            .map(|s| SegmentView {
                start: s.start,
                cursor: s.cursor,
                end: s.end,
                owner: s.owner,
                rate: s.owner.and_then(|id| self.conns.get(&id)).map_or(Rate(0), |c| c.meter.rate()),
                helper: s.helper.map(|h| h.id),
            })
            .collect()
    }

    /// The most recent culls, oldest first.
    pub fn culls(&self) -> &[Cull] {
        &self.culls
    }

    /// Forgets which connections looked slow, e.g. while a rate limit evens them out.
    pub fn forgive_slow(&mut self) {
        self.conns.values_mut().for_each(|c| {
            c.slow_since = None;
            c.trickle_since = None;
        });
    }

    fn retire(&mut self, id: ConnId) {
        let Some(conn) = self.conns.get_mut(&id) else { return };
        conn.retired = true;
        if let Some(seg) = conn.segment.take() {
            self.disown(seg, id);
        }
    }

    /// Takes `id` off its segment. An owner's racing helper carries on as the owner; any bytes
    /// between the owner's cursor and where the helper started go back to the pool.
    fn disown(&mut self, seg: usize, id: ConnId) {
        let s = &mut self.segments[seg];
        if s.helper.is_some_and(|h| h.id == id) {
            s.helper = None;
        }
        if s.owner != Some(id) {
            return;
        }
        s.owner = None;
        let Some(h) = s.helper.take() else { return };
        let gap = ByteRange::new(s.cursor, h.start);
        s.start = h.start;
        s.cursor = h.cursor;
        s.requested = s.end;
        s.owner = Some(h.id);
        if let Some(gap) = gap {
            self.add_work(gap);
        }
    }

    fn note_cull(&mut self, conn: ConnId, median: Rate, now: Instant) {
        let rate = self.conns.get(&conn).map_or(Rate(0), |c| c.meter.rate());
        if self.culls.len() == CULLS_KEPT {
            self.culls.remove(0);
        }
        self.culls.push(Cull { conn, rate, median, at: now });
    }

    fn take_unowned(&mut self, id: ConnId) -> Option<usize> {
        if self.focus.is_some() {
            return self.take_focused(id);
        }
        let (i, seg) = self
            .segments
            .iter_mut()
            .enumerate()
            .filter(|(_, s)| s.owner.is_none() && s.remaining() > 0)
            .max_by_key(|(_, s)| s.remaining())?;
        seg.owner = Some(id);
        Some(i)
    }

    fn take_from_slow(&mut self, id: ConnId, now: Instant) -> Option<usize> {
        let me = &self.conns[&id];
        if !is_warm(me, &self.policy, now) {
            return None;
        }
        let min_left = me.meter.rate().0.saturating_mul(self.policy.cull_min_gain.as_secs()).max(1);
        let cutoff = now.checked_sub(self.policy.cull_after)?;
        let (&victim, seg) = self
            .conns
            .iter()
            .filter(|&(&other, c)| other != id && !c.retired && c.slow_since.is_some_and(|t| t <= cutoff))
            .filter_map(|(other, c)| Some((other, c.segment?)))
            .filter(|&(&other, seg)| {
                let s = &self.segments[seg];
                s.owner == Some(other) && s.helper.is_none() && s.remaining() >= min_left
            })
            .min_by_key(|(other, _)| self.conns[other].meter.rate())?;
        let median = median(self.warm_rates(now)).unwrap_or_default();
        self.note_cull(victim, median, now);
        self.retire(victim);
        self.segments[seg].owner = Some(id);
        tracing::debug!(victim, by = id, "culled slow connection");
        Some(seg)
    }

    /// Drops the slowest connection that has trickled for `trickle_after`, if it would need at
    /// least `cull_min_gain` to finish its range and others are left to carry on; the pool opens
    /// a replacement for the freed range.
    /// Uses the speeds of the last `tick`.
    pub fn drop_trickling(&mut self, now: Instant) -> Option<ConnId> {
        let cutoff = now.checked_sub(self.policy.trickle_after)?;
        let median = self.median?;
        if self.active() < 2 {
            return None;
        }
        let holds_up = |c: &Conn| {
            let left = c.segment.map_or(0, |s| self.segments[s].remaining());
            left > 0 && eta(left, c.meter.rate().0) >= self.policy.cull_min_gain
        };
        let victim = self
            .conns
            .iter()
            .filter(|(_, c)| !c.retired && c.trickle_since.is_some_and(|t| t <= cutoff) && holds_up(c))
            .min_by_key(|(_, c)| c.meter.rate())
            .map(|(&id, _)| id)?;
        tracing::debug!(victim, %median, "dropped trickling connection");
        self.note_cull(victim, median, now);
        self.retire(victim);
        Some(victim)
    }

    fn warm_rates(&self, now: Instant) -> Vec<Rate> {
        self.conns
            .values()
            .filter(|c| !c.retired && is_warm(c, &self.policy, now))
            .map(|c| c.meter.rate())
            .collect()
    }

    fn steal(&mut self, id: ConnId) -> Option<usize> {
        let victim = self
            .segments
            .iter()
            .enumerate()
            .filter(|(_, s)| s.owner.is_some() && s.helper.is_none())
            .max_by_key(|(_, s)| s.remaining())
            .map(|(i, _)| i)?;
        let rest = self.segments[victim].rest()?;
        let (keep, give) = rest.split_mid(self.policy.min_split)?;
        // Prefer cutting after the victim's in-flight request so its response completes intact.
        let requested = self.segments[victim].requested.min(rest.end());
        let cut_after = requested > keep.end() && rest.end() - requested >= self.policy.min_split.max(1);
        let (keep, give) = if cut_after { rest.split_at(requested)? } else { (keep, give) };
        let shrunk = &mut self.segments[victim];
        shrunk.end = keep.end();
        shrunk.requested = shrunk.requested.min(shrunk.end);
        self.add_work(give);
        let seg = self.segments.len() - 1;
        self.segments[seg].owner = Some(id);
        Some(seg)
    }

    /// Endgame: picks the unsplittable piece whose owner would take longest, if `id` would
    /// clearly finish it sooner, and starts `id` on it from the owner's current position.
    fn join_tail(&mut self, id: ConnId, now: Instant) -> Option<usize> {
        let mine = self.conns[&id].meter.estimate(now).0;
        if mine == 0 {
            return None;
        }
        let at_least = self.policy.endgame_after;
        let (seg, _) = self
            .segments
            .iter()
            .enumerate()
            .filter(|(_, s)| s.helper.is_none() && s.remaining() > 0)
            .filter_map(|(i, s)| {
                let owner = self.conns.get(&s.owner.filter(|&o| o != id)?)?;
                let theirs = eta(s.remaining(), owner.meter.rate().0);
                let ours = eta(s.remaining(), mine);
                (theirs >= at_least && ours.saturating_mul(3) <= theirs.saturating_mul(2))
                    .then_some((i, theirs))
            })
            .max_by_key(|&(_, theirs)| theirs)?;
        let s = &mut self.segments[seg];
        tracing::debug!(helper = id, owner = ?s.owner, left = s.remaining(), "endgame: racing a slow tail");
        s.helper = Some(Helper { id, start: s.cursor, cursor: s.cursor });
        Some(seg)
    }

    /// The next request of a racing helper.
    fn keep_helping(&mut self, id: ConnId) -> Option<ByteRange> {
        let seg = self.conns[&id].segment?;
        let window = self.request_len(id);
        let s = &self.segments[seg];
        let h = s.helper.filter(|h| h.id == id && h.cursor < s.end)?;
        ByteRange::new(h.cursor, s.end.min(h.cursor.saturating_add(window)))
    }

    #[expect(clippy::cast_possible_truncation, reason = "clamped to u64 range")]
    fn request_len(&self, id: ConnId) -> u64 {
        let rate = u128::from(self.conns.get(&id).map_or(0, |c| c.meter.rate().0));
        let len = (rate * self.policy.request_time.as_millis() / 1000).min(u128::from(u64::MAX)) as u64;
        len.max(self.policy.request_min).min(self.policy.request_max)
    }
}

/// Time to transfer `bytes` at `rate`; effectively forever when nothing arrives.
fn eta(bytes: u64, rate: u64) -> Duration {
    bytes.saturating_mul(1000).checked_div(rate).map_or(Duration::MAX, Duration::from_millis)
}

fn is_warm(c: &Conn, policy: &Policy, now: Instant) -> bool {
    c.meter.total() >= policy.warm_bytes || c.meter.age(now) >= policy.warm_after
}

fn median(mut rates: Vec<Rate>) -> Option<Rate> {
    rates.sort_unstable();
    rates.get(rates.len() / 2).copied()
}

#[expect(clippy::cast_precision_loss, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn scale(rate: Rate, factor: f64) -> Rate {
    Rate((rate.0 as f64 * factor) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;

    /// Unbounded requests: each assignment covers the whole remaining segment.
    fn unbounded() -> Policy {
        Policy { request_min: u64::MAX, request_max: u64::MAX, ..Policy::default() }
    }

    fn sched(len: u64) -> Scheduler {
        Scheduler::new([ByteRange::up_to(len)], unbounded())
    }

    #[test]
    fn bounded_requests_continue_own_segment() {
        let now = Instant::now();
        let mut s = Scheduler::new([ByteRange::up_to(100 * MIB)], Policy::default());
        assert_eq!(s.assign(1, now), ByteRange::new(0, 4 * MIB));
        assert!(!feed(&mut s, 1, 4 * MIB, now).stop);
        assert_eq!(s.assign(1, now), ByteRange::new(4 * MIB, 8 * MIB));
    }

    #[test]
    fn steal_cuts_after_in_flight_request() {
        let now = Instant::now();
        let policy = Policy { request_min: 60 * MIB, ..Policy::default() };
        let mut s = Scheduler::new([ByteRange::up_to(100 * MIB)], policy);
        assert_eq!(s.assign(1, now), ByteRange::new(0, 60 * MIB));
        feed(&mut s, 1, 10 * MIB, now);
        assert_eq!(s.assign(2, now), ByteRange::new(60 * MIB, 100 * MIB));
        let g = feed(&mut s, 1, 50 * MIB, now);
        assert!(g.stop && g.offset + g.len as u64 == 60 * MIB, "victim's response completes intact");
    }

    fn feed(s: &mut Scheduler, id: ConnId, bytes: u64, now: Instant) -> Grant {
        s.advance(id, usize::try_from(bytes).unwrap(), now)
    }

    #[test]
    fn steals_half_of_largest() {
        let now = Instant::now();
        let mut s = sched(100 * MIB);
        assert_eq!(s.assign(1, now), Some(ByteRange::up_to(100 * MIB)));
        feed(&mut s, 1, 10 * MIB, now);
        assert_eq!(s.assign(2, now), ByteRange::new(55 * MIB, 100 * MIB));
        let grant = feed(&mut s, 1, 50 * MIB, now);
        assert_eq!(grant, Grant { offset: 10 * MIB, len: usize::try_from(45 * MIB).unwrap(), stop: true });
    }

    #[test]
    fn finished_connection_is_reused() {
        let now = Instant::now();
        let mut s = sched(8 * MIB);
        s.assign(1, now);
        let b = s.assign(2, now).unwrap();
        assert_eq!(b, ByteRange::new(4 * MIB, 8 * MIB).unwrap());
        assert!(feed(&mut s, 2, b.len(), now).stop);
        assert_eq!(s.assign(2, now), ByteRange::new(2 * MIB, 4 * MIB));
    }

    #[test]
    fn releases_work_on_failure() {
        let now = Instant::now();
        let mut s = sched(10 * MIB);
        s.assign(1, now);
        feed(&mut s, 1, MIB, now);
        s.release(1);
        assert_eq!(s.assign(2, now), ByteRange::new(MIB, 10 * MIB));
    }

    #[test]
    fn culls_slow_connection() {
        let t0 = Instant::now();
        let mut s = sched(1000 * MIB);
        s.assign(1, t0);
        let fast_range = s.assign(2, t0).unwrap();
        let mut now = t0;
        for _ in 0..50 {
            now += Duration::from_millis(100);
            feed(&mut s, 1, 1 << 10, now);
            feed(&mut s, 2, MIB, now);
            s.tick(now);
        }
        let left = feed(&mut s, 2, fast_range.len(), now);
        assert!(left.stop);
        let taken = s.assign(2, now).unwrap();
        assert!(taken.start() < fast_range.start(), "fast connection took the slow one's remainder");
        assert!(feed(&mut s, 1, 1, now).stop, "slow connection is told to stop");
        assert_eq!(s.assign(1, now), None, "and gets no new work");
    }

    #[test]
    fn no_cull_when_speeds_are_close() {
        let t0 = Instant::now();
        let mut s = sched(1000 * MIB);
        s.assign(1, t0);
        let r2 = s.assign(2, t0).unwrap();
        let mut now = t0;
        for _ in 0..50 {
            now += Duration::from_millis(100);
            feed(&mut s, 1, MIB / 2, now);
            feed(&mut s, 2, MIB, now);
            s.tick(now);
        }
        feed(&mut s, 2, r2.len(), now);
        s.assign(2, now);
        assert!(!feed(&mut s, 1, 1, now).stop);
    }

    /// Feeds `slow` and `fast` 100 ms apart until `fast` finishes its request.
    fn race(s: &mut Scheduler, slow: ConnId, fast: ConnId, now: &mut Instant) {
        loop {
            *now += Duration::from_millis(100);
            feed(s, slow, 6_400, *now);
            if feed(s, fast, 100_000, *now).stop {
                return;
            }
        }
    }

    #[test]
    fn endgame_races_a_slow_tail() {
        let mut now = Instant::now();
        let mut s = sched(4 * MIB);
        s.assign(1, now);
        assert_eq!(s.assign(2, now), ByteRange::new(2 * MIB, 4 * MIB));
        race(&mut s, 1, 2, &mut now);
        let tail = s.assign(2, now).unwrap();
        let view = s.segments().into_iter().find(|v| v.owner == Some(1)).unwrap();
        assert_eq!((tail.start(), tail.end()), (view.cursor, view.end), "joins at the owner's position");
        assert_eq!(view.helper, Some(2));
        assert!(feed(&mut s, 2, tail.len(), now).stop);
        assert!(s.is_complete());
        assert!(feed(&mut s, 1, 1, now).stop, "the slow owner is cancelled");
    }

    #[test]
    fn endgame_owner_can_still_win() {
        let mut now = Instant::now();
        let mut s = sched(4 * MIB);
        s.assign(1, now);
        s.assign(2, now);
        race(&mut s, 1, 2, &mut now);
        let tail = s.assign(2, now).unwrap();
        feed(&mut s, 2, 1000, now);
        let g = feed(&mut s, 1, 2 * MIB, now);
        assert!(g.stop && g.offset + g.len as u64 == tail.end());
        assert!(s.is_complete());
        assert!(feed(&mut s, 2, 1, now).stop);
    }

    #[test]
    fn endgame_helper_takes_over_a_failed_owner() {
        let mut now = Instant::now();
        let mut s = sched(4 * MIB);
        s.assign(1, now);
        s.assign(2, now);
        race(&mut s, 1, 2, &mut now);
        let tail = s.assign(2, now).unwrap();
        feed(&mut s, 2, 1000, now);
        s.release(1);
        let g = feed(&mut s, 2, tail.len(), now);
        assert!(g.stop && g.offset + g.len as u64 == tail.end());
        assert!(s.is_complete());
    }

    #[test]
    fn a_young_fast_connection_can_race() {
        let t0 = Instant::now();
        let mut s = sched(4 * MIB);
        s.assign(1, t0);
        let r = s.assign(2, t0 + Duration::from_secs(2)).unwrap();
        let mut now = t0;
        for _ in 0..20 {
            now += Duration::from_millis(100);
            feed(&mut s, 1, 6_400, now);
        }
        // All of its range within its first few milliseconds: no full meter window yet.
        assert!(feed(&mut s, 2, r.len(), now + Duration::from_millis(5)).stop);
        assert!(s.assign(2, now + Duration::from_millis(5)).is_some());
    }

    #[test]
    fn no_endgame_when_the_owner_is_fast() {
        let now = Instant::now();
        let mut s = sched(4 * MIB);
        s.assign(1, now);
        let r = s.assign(2, now).unwrap();
        let later = now + Duration::from_millis(500);
        feed(&mut s, 1, MIB + MIB / 2, later);
        assert!(feed(&mut s, 2, r.len(), later).stop);
        assert_eq!(s.assign(2, later), None, "owner finishes within a second anyway");
    }

    #[test]
    fn drops_a_trickling_connection() {
        let t0 = Instant::now();
        let mut s = sched(1000 * MIB);
        for id in 1..=3 {
            s.assign(id, t0);
        }
        let mut now = t0;
        let mut dropped = None;
        for _ in 0..120 {
            now += Duration::from_millis(100);
            feed(&mut s, 1, MIB, now);
            feed(&mut s, 2, MIB, now);
            feed(&mut s, 3, 1 << 10, now);
            s.tick(now);
            dropped = dropped.or(s.drop_trickling(now));
        }
        assert_eq!(dropped, Some(3));
        assert!(now - s.culls()[0].at >= Duration::from_secs(2), "after the trickle window");
        assert!(s.culls()[0].median.0 > 5_000_000);
        assert!(feed(&mut s, 3, 1, now).stop);
        assert_eq!(s.assign(3, now), None);
        let replacement = s.assign(4, now).unwrap();
        assert!(replacement.len() > 100 * MIB, "the dropped range goes to a new connection");
    }

    #[test]
    fn tiny_pieces_are_not_split() {
        let now = Instant::now();
        let mut s = sched(MIB);
        s.assign(1, now);
        assert_eq!(s.assign(2, now), None);
        assert!(!s.has_spare_work());
    }

    #[test]
    fn focus_takes_work_nearest_the_playhead() {
        let now = Instant::now();
        let mut s = sched(100 * MIB);
        s.focus(Some(0));
        assert_eq!(s.assign(1, now), ByteRange::new(0, 100 * MIB));
        feed(&mut s, 1, MIB, now);
        // A seek far ahead: the busy connection moves there; what it left waits.
        s.focus(Some(80 * MIB));
        assert!(feed(&mut s, 1, MIB, now).stop, "the response in flight is dropped");
        assert_eq!(s.assign(1, now), ByteRange::new(80 * MIB, 100 * MIB));
        // A free connection takes the work closest after the playhead.
        s.join(2, now);
        s.focus(Some(30 * MIB));
        assert_eq!(s.assign(2, now), ByteRange::new(30 * MIB, 80 * MIB));
        s.join(3, now);
        s.focus(Some(10 * MIB));
        assert_eq!(s.assign(3, now), ByteRange::new(10 * MIB, 30 * MIB));
        // Close behind a connection: just wait for it.
        s.focus(Some(10 * MIB + 1000));
        assert!(!feed(&mut s, 3, 1000, now).stop);
    }

    #[test]
    fn completes_under_random_interleaving() {
        let racing = Policy { endgame_after: Duration::ZERO, min_split: 4 * MIB, ..Policy::default() };
        for policy in [unbounded(), Policy::default(), racing] {
            random_interleaving(policy);
        }
    }

    fn random_interleaving(policy: Policy) {
        let mut now = Instant::now();
        let mut s = Scheduler::new([ByteRange::up_to(64 * MIB)], policy);
        let mut written = haul_types::RangeSet::new();
        let mut rng = 0x2545_F491_4F6C_DD1D_u64;
        let mut live: Vec<ConnId> = Vec::new();
        for step in 0..100_000 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            now += Duration::from_millis(1);
            if live.len() < 8 && rng % 7 == 0 {
                let id = u32::try_from(step).unwrap();
                if s.assign(id, now).is_some() {
                    live.push(id);
                }
            }
            if live.is_empty() {
                if s.is_complete() {
                    break;
                }
                let id = u32::MAX - u32::try_from(step).unwrap();
                s.assign(id, now);
                live.push(id);
            }
            let id = live[usize::try_from(rng % live.len() as u64).unwrap()];
            if rng % 97 == 0 {
                s.release(id);
                live.retain(|&c| c != id);
                continue;
            }
            let g = s.advance(id, usize::try_from(rng % (512 << 10)).unwrap() + 1, now);
            written.insert(ByteRange::new(g.offset, g.offset + g.len as u64).unwrap());
            if g.stop && s.assign(id, now).is_none() {
                live.retain(|&c| c != id);
            }
        }
        assert!(s.is_complete());
        assert_eq!(written.ranges(), [ByteRange::up_to(64 * MIB)]);
    }
}
