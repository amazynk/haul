use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use haul_types::{ByteRange, Checksum, Rate};
use tokio::task::JoinSet;

use crate::{
    erased::{DynBody, DynConn, DynSource},
    source::{Body, Connection, Probe, Source, SourceError, Span, Validator},
};

/// Bytes compared between mirrors before they're trusted.
const SAMPLE: u64 = 16 << 10;
/// Consecutive failures that drop a mirror.
const MAX_FAILURES: u32 = 4;
/// A response that delivers this much (or all it should) counts as a success.
const HEALTHY: u64 = 1 << 20;
/// A mirror's speed counts once its connections have streamed this long in total.
const MEASURED: Duration = Duration::from_secs(1);
/// Older measurements fade: past this much streaming time, the tally is halved.
const TALLY_SPAN: Duration = Duration::from_secs(8);
/// Requests remembered for blaming bad pieces on a mirror.
const SERVED_LOG: usize = 4096;

/// One file served from several places. Connections are spread across the mirrors that agree
/// with the first one on size and on a sample of the content, in proportion to each mirror's
/// measured speed per connection; a mirror that fails repeatedly, answers inconsistently or
/// serves pieces that fail verification is dropped while the others carry on.
pub struct Mirrors {
    shared: Arc<Shared>,
    /// After the first mirror answers, how long the others get to answer too.
    grace: Duration,
    /// Overrides the probed file name (e.g. from a Metalink).
    name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorStatus {
    pub label: String,
    pub alive: bool,
    pub connections: usize,
    /// Why it was dropped.
    pub dropped: Option<String>,
    /// Measured speed of one of its connections, once known.
    pub rate: Option<Rate>,
    pub bytes: u64,
}

struct Shared {
    sources: Vec<DynSource>,
    state: Mutex<State>,
}

struct State {
    mirrors: Vec<Mirror>,
    primary: usize,
    /// Warm connections left from probing.
    idle: Vec<(usize, DynConn)>,
    /// Recent requests and the mirror that answered each.
    served: Vec<(ByteRange, usize)>,
}

struct Mirror {
    label: String,
    dropped: Option<String>,
    active: usize,
    failures: u32,
    validator: Option<Validator>,
    tally: Tally,
    bytes: u64,
    /// Bad pieces it shared the blame for.
    strikes: u32,
}

impl Mirror {
    fn new(label: String) -> Self {
        Self {
            label,
            dropped: None,
            active: 0,
            failures: 0,
            validator: None,
            tally: Tally::default(),
            bytes: 0,
            strikes: 0,
        }
    }
}

/// Bytes and the connection time spent streaming them, summed over a mirror's connections.
#[derive(Debug, Default, Clone, Copy)]
struct Tally {
    bytes: u64,
    busy: Duration,
}

impl Tally {
    fn add(&mut self, bytes: u64, busy: Duration) {
        self.bytes += bytes;
        self.busy += busy;
        if self.busy > TALLY_SPAN {
            self.bytes /= 2;
            self.busy /= 2;
        }
    }

    fn rate(self) -> Option<Rate> {
        (self.busy >= MEASURED).then(|| Rate::measured(self.bytes, self.busy))
    }
}

impl std::fmt::Debug for Mirrors {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mirrors").field("status", &self.status()).finish_non_exhaustive()
    }
}

impl Mirrors {
    /// `sources` in order of preference, each with a label (its URL) for display.
    pub fn new(sources: impl IntoIterator<Item = (String, DynSource)>) -> Self {
        let (labels, sources): (Vec<_>, Vec<_>) = sources.into_iter().unzip();
        let mirrors = labels.into_iter().map(Mirror::new).collect();
        let state = Mutex::new(State { mirrors, primary: 0, idle: Vec::new(), served: Vec::new() });
        Self { shared: Arc::new(Shared { sources, state }), grace: Duration::from_secs(3), name: None }
    }

    #[must_use]
    pub fn name(mut self, name: Option<String>) -> Self {
        self.name = name;
        self
    }

    #[must_use]
    pub fn grace(mut self, grace: Duration) -> Self {
        self.grace = grace;
        self
    }

    pub fn status(&self) -> Vec<MirrorStatus> {
        self.shared
            .state()
            .mirrors
            .iter()
            .map(|m| MirrorStatus {
                label: m.label.clone(),
                alive: m.dropped.is_none(),
                connections: m.active,
                dropped: m.dropped.clone(),
                rate: m.tally.rate(),
                bytes: m.bytes,
            })
            .collect()
    }

    /// Probes every mirror at once; waits for the rest only briefly once one has answered.
    async fn probe_all(&self) -> Vec<(usize, Result<(Probe, DynConn), SourceError>)> {
        let mut probes = JoinSet::new();
        for (i, source) in self.shared.sources.iter().enumerate() {
            let source = source.clone();
            probes.spawn(async move { (i, source.probe().await) });
        }
        let mut results = Vec::new();
        let mut deadline = None;
        loop {
            let next = match deadline {
                Some(at) => match tokio::time::timeout_at(at, probes.join_next()).await {
                    Ok(next) => next,
                    Err(_) => break,
                },
                None => probes.join_next().await,
            };
            let Some(joined) = next else { break };
            let Ok((i, result)) = joined else { continue };
            if result.is_ok() && deadline.is_none() {
                deadline = Some(tokio::time::Instant::now() + self.grace);
            }
            results.push((i, result));
        }
        probes.abort_all();
        results.sort_by_key(|(i, _)| *i);
        results
    }
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn drop_mirror(&self, i: usize, why: String) {
        let mut st = self.state();
        if st.mirrors[i].dropped.is_none() {
            tracing::info!(mirror = st.mirrors[i].label, why, "dropping mirror");
            st.mirrors[i].dropped = Some(why);
        }
        st.idle.retain(|(m, _)| *m != i);
    }

    fn alive(&self) -> usize {
        self.state().mirrors.iter().filter(|m| m.dropped.is_none()).count()
    }

    /// Counts a failure; true when the mirror is dropped because of it.
    fn failed(&self, i: usize, e: &SourceError) -> bool {
        let fatal = match e {
            SourceError::Changed | SourceError::RangeIgnored | SourceError::Redirects => true,
            SourceError::Status(code) if *code < 500 => true,
            // Throttling is handled by the engine; a closed keep-alive connection is routine.
            SourceError::Throttled { .. } | SourceError::Closed => false,
            _ => {
                let mut st = self.state();
                st.mirrors[i].failures += 1;
                st.mirrors[i].failures >= MAX_FAILURES
            }
        };
        // The last mirror standing reports its own errors.
        if fatal && self.alive() > 1 {
            self.drop_mirror(i, e.to_string());
            true
        } else {
            false
        }
    }

    fn succeeded(&self, i: usize) {
        self.state().mirrors[i].failures = 0;
    }

    /// The live mirror furthest below its share of connections, with a slot reserved on it so
    /// concurrent connects spread out. Shares follow measured speed per connection; a mirror not
    /// yet measured counts as average, and ties go to the more preferred mirror.
    fn pick(&self, skip: &[usize]) -> Option<usize> {
        let mut st = self.state();
        let live: Vec<usize> =
            (0..st.mirrors.len()).filter(|i| st.mirrors[*i].dropped.is_none() && !skip.contains(i)).collect();
        let measured: Vec<u64> =
            live.iter().filter_map(|&i| st.mirrors[i].tally.rate()).map(|r| r.0).collect();
        let average = measured.iter().sum::<u64>().checked_div(measured.len() as u64).unwrap_or(1).max(1);
        let speed = |i: usize| st.mirrors[i].tally.rate().map_or(average, |r| r.0.max(1));
        let total: u64 = live.iter().map(|&i| speed(i)).sum();
        let conns: usize = live.iter().map(|&i| st.mirrors[i].active).sum::<usize>() + 1;
        #[expect(clippy::cast_precision_loss, reason = "a share estimate")]
        let deficit = |i: usize| speed(i) as f64 / total as f64 * conns as f64 - st.mirrors[i].active as f64;
        let i = live
            .iter()
            .copied()
            .reduce(|best, i| if deficit(i) > deficit(best) + 1e-9 { i } else { best })?;
        st.mirrors[i].active += 1;
        Some(i)
    }

    fn record(&self, mirror: usize, bytes: u64, busy: Duration) {
        let mut st = self.state();
        st.mirrors[mirror].tally.add(bytes, busy);
        st.mirrors[mirror].bytes += bytes;
    }

    fn served(&self, mirror: usize, range: ByteRange) {
        let mut st = self.state();
        if st.served.len() >= SERVED_LOG {
            st.served.drain(..SERVED_LOG / 2);
        }
        st.served.push((range, mirror));
    }

    /// Blames the mirrors that served `range`: one alone is dropped, several each get a strike
    /// and go at their second.
    fn blame(&self, range: ByteRange) {
        let culprits: Vec<usize> = {
            let mut st = self.state();
            let overlaps = |r: &ByteRange| r.start() < range.end() && range.start() < r.end();
            let mut culprits: Vec<usize> =
                st.served.iter().filter(|(r, _)| overlaps(r)).map(|(_, m)| *m).collect();
            culprits.sort_unstable();
            culprits.dedup();
            st.served.retain(|(r, _)| !overlaps(r));
            for &m in &culprits {
                st.mirrors[m].strikes += 1;
            }
            let alone = culprits.len() == 1;
            culprits.into_iter().filter(|&m| alone || st.mirrors[m].strikes >= 2).collect()
        };
        for m in culprits {
            if self.alive() > 1 {
                self.drop_mirror(
                    m,
                    format!("served bytes {}-{} that failed verification", range.start(), range.end()),
                );
            }
        }
    }

    fn unreserve(&self, i: usize) {
        let mut st = self.state();
        st.mirrors[i].active = st.mirrors[i].active.saturating_sub(1);
    }

    fn wrap(self: &Arc<Self>, mirror: usize, conn: DynConn) -> MirrorConn {
        self.state().mirrors[mirror].active += 1;
        self.reserved(mirror, conn)
    }

    /// For a slot already counted by `pick`.
    fn reserved(self: &Arc<Self>, mirror: usize, conn: DynConn) -> MirrorConn {
        MirrorConn { shared: Arc::clone(self), mirror, conn }
    }
}

impl Source for Mirrors {
    type Conn = MirrorConn;

    async fn probe(&self) -> Result<(Probe, MirrorConn), SourceError> {
        let shared = &self.shared;
        if shared.sources.len() == 1 {
            let (mut probe, conn) = shared.sources[0].probe().await?;
            shared.state().mirrors[0].validator.clone_from(&probe.validator);
            probe.filename = self.name.clone().or(probe.filename);
            return Ok((probe, shared.wrap(0, conn)));
        }
        let mut answered = Vec::new();
        let mut first_error = None;
        for (i, result) in self.probe_all().await {
            match result {
                Ok(ok) => answered.push((i, ok)),
                Err(e) => {
                    shared.drop_mirror(i, e.to_string());
                    first_error.get_or_insert(e);
                }
            }
        }
        let Some((_, (primary, _))) = answered.first() else {
            return Err(first_error.unwrap_or(SourceError::Closed));
        };
        let primary = primary.clone();
        let mut agreeing = Vec::new();
        for (i, (probe, conn)) in answered {
            if probe.size != primary.size {
                shared.drop_mirror(i, format!("size {:?} differs from {:?}", probe.size, primary.size));
            } else if !agreeing.is_empty() && !probe.ranges {
                shared.drop_mirror(i, "no range support".into());
            } else {
                shared.state().mirrors[i].validator = probe.validator;
                agreeing.push((i, conn));
            }
        }
        let agreeing = match primary.size {
            Some(size) if primary.ranges && agreeing.len() > 1 => {
                compare_samples(shared, agreeing, size).await
            }
            _ => agreeing,
        };
        let mut agreeing = agreeing.into_iter();
        let Some((first, conn)) = agreeing.next() else {
            return Err(first_error.unwrap_or(SourceError::Closed));
        };
        let mut st = shared.state();
        st.primary = first;
        st.idle.extend(agreeing);
        drop(st);
        let probe = Probe { filename: self.name.clone().or(primary.filename), ..primary };
        Ok((probe, shared.wrap(first, conn)))
    }

    async fn connect(&self) -> Result<MirrorConn, SourceError> {
        let shared = &self.shared;
        let mut tried = Vec::new();
        let mut last = SourceError::Closed;
        while let Some(i) = shared.pick(&tried) {
            let idle = {
                let mut st = shared.state();
                st.idle.iter().position(|(m, _)| *m == i).map(|at| st.idle.swap_remove(at).1)
            };
            if let Some(conn) = idle {
                return Ok(shared.reserved(i, conn));
            }
            match shared.sources[i].connect().await {
                Ok(conn) => return Ok(shared.reserved(i, conn)),
                Err(e) => {
                    shared.unreserve(i);
                    tracing::debug!(mirror = i, error = %e, "mirror connect failed");
                    shared.failed(i, &e);
                    last = e;
                    tried.push(i);
                }
            }
        }
        Err(last)
    }

    fn reject(&self, range: ByteRange) {
        self.shared.blame(range);
    }

    fn checksum(&self) -> Option<Checksum> {
        let primary = self.shared.state().primary;
        self.shared.sources[primary]
            .checksum()
            .or_else(|| self.shared.sources.iter().find_map(Source::checksum))
    }
}

/// Fetches the same few bytes from every mirror and keeps the largest group that agrees,
/// breaking ties in favour of the most preferred mirror.
async fn compare_samples(shared: &Shared, conns: Vec<(usize, DynConn)>, size: u64) -> Vec<(usize, DynConn)> {
    let start = (size / 2).saturating_sub(SAMPLE / 2);
    let Some(range) = ByteRange::new(start, size.min(start + SAMPLE)).filter(|r| !r.is_empty()) else {
        return conns;
    };
    let mut fetches = JoinSet::new();
    for (i, mut conn) in conns {
        let validator = shared.state().mirrors[i].validator.clone();
        fetches.spawn(async move {
            let sample = read_sample(&mut conn, range, validator.as_ref()).await;
            (i, conn, sample)
        });
    }
    let mut results = Vec::new();
    while let Some(joined) = fetches.join_next().await {
        if let Ok(result) = joined {
            results.push(result);
        }
    }
    results.sort_by_key(|(i, ..)| *i);
    let mut votes: HashMap<Bytes, (usize, usize)> = HashMap::new();
    for (i, _, sample) in &results {
        if let Ok(bytes) = sample {
            let entry = votes.entry(bytes.clone()).or_insert((0, *i));
            entry.0 += 1;
        }
    }
    let winner =
        votes.into_iter().max_by_key(|(_, (count, first))| (*count, usize::MAX - first)).map(|(b, _)| b);
    let mut kept = Vec::new();
    for (i, conn, sample) in results {
        match sample {
            Ok(bytes) if Some(&bytes) == winner.as_ref() => kept.push((i, conn)),
            Ok(_) => shared.drop_mirror(i, "serves different content".into()),
            Err(e) => shared.drop_mirror(i, e.to_string()),
        }
    }
    kept
}

async fn read_sample(
    conn: &mut DynConn,
    range: ByteRange,
    validator: Option<&Validator>,
) -> Result<Bytes, SourceError> {
    let mut body = conn.fetch(Span::Range(range), validator).await?;
    let want = usize::try_from(range.len()).unwrap_or(usize::MAX);
    let mut buf = BytesMut::with_capacity(want);
    while buf.len() < want {
        match body.chunk().await? {
            Some(chunk) => buf.extend_from_slice(&chunk),
            None => return Err(SourceError::Truncated),
        }
    }
    buf.truncate(want);
    // Reading to the end lets the connection be reused.
    let _ = body.chunk().await;
    Ok(buf.freeze())
}

/// A connection to one of the mirrors.
pub struct MirrorConn {
    shared: Arc<Shared>,
    mirror: usize,
    conn: DynConn,
}

impl std::fmt::Debug for MirrorConn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MirrorConn").field("mirror", &self.mirror).finish_non_exhaustive()
    }
}

impl Drop for MirrorConn {
    fn drop(&mut self) {
        let mut st = self.shared.state();
        st.mirrors[self.mirror].active = st.mirrors[self.mirror].active.saturating_sub(1);
    }
}

impl Connection for MirrorConn {
    type Body = MirrorBody;

    async fn fetch(&mut self, span: Span, validator: Option<&Validator>) -> Result<MirrorBody, SourceError> {
        let (dropped, own) = {
            let st = self.shared.state();
            let m = &st.mirrors[self.mirror];
            (m.dropped.is_some(), m.validator.clone())
        };
        if dropped {
            return Err(SourceError::Closed);
        }
        // Each server has its own validators; the engine only knows the first mirror's.
        let validator = validator.and(own.as_ref());
        match self.conn.fetch(span, validator).await {
            Ok(body) => {
                if let Span::Range(range) = span {
                    self.shared.served(self.mirror, range);
                }
                let (shared, mirror) = (Arc::clone(&self.shared), self.mirror);
                Ok(MirrorBody { shared, mirror, body, got: 0, last: Instant::now() })
            }
            // A dropped mirror's work moves to another: the engine reconnects on `Closed`.
            Err(e) if self.shared.failed(self.mirror, &e) => Err(SourceError::Closed),
            Err(e) => Err(e),
        }
    }

    fn protocol(&self) -> Option<&'static str> {
        self.conn.protocol()
    }
}

pub struct MirrorBody {
    shared: Arc<Shared>,
    mirror: usize,
    body: DynBody,
    /// Bytes delivered; enough of them clears the mirror's failure count.
    got: u64,
    last: Instant,
}

impl std::fmt::Debug for MirrorBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MirrorBody").field("mirror", &self.mirror).finish_non_exhaustive()
    }
}

impl Body for MirrorBody {
    async fn chunk(&mut self) -> Result<Option<Bytes>, SourceError> {
        match self.body.chunk().await {
            Ok(chunk) => {
                let now = Instant::now();
                let busy = now.duration_since(std::mem::replace(&mut self.last, now));
                self.shared.record(self.mirror, chunk.as_ref().map_or(0, |c| c.len() as u64), busy);
                let before = self.got;
                self.got += chunk.as_ref().map_or(HEALTHY, |c| c.len() as u64);
                if before < HEALTHY && self.got >= HEALTHY {
                    self.shared.succeeded(self.mirror);
                }
                Ok(chunk)
            }
            Err(e) => {
                self.shared.failed(self.mirror, &e);
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared(n: usize) -> Shared {
        let mirrors = (0..n).map(|i| Mirror::new(format!("m{i}"))).collect();
        let state = Mutex::new(State { mirrors, primary: 0, idle: Vec::new(), served: Vec::new() });
        Shared { sources: Vec::new(), state }
    }

    fn picks(s: &Shared, n: usize) -> Vec<usize> {
        let mut counts = vec![0; s.state().mirrors.len()];
        for _ in 0..n {
            counts[s.pick(&[]).unwrap()] += 1;
        }
        counts
    }

    #[test]
    fn spreads_evenly_until_measured() {
        let s = shared(3);
        assert_eq!(s.pick(&[]), Some(0));
        assert_eq!(s.pick(&[]), Some(1));
        assert_eq!(s.pick(&[1]), Some(2));
        assert_eq!(picks(&s, 3), [1, 1, 1]);
    }

    #[test]
    fn connections_follow_speed() {
        let s = shared(3);
        s.record(0, 8 << 20, Duration::from_secs(1));
        s.record(1, 1 << 20, Duration::from_secs(1));
        assert_eq!(picks(&s, 10), [6, 1, 3], "the unmeasured one counts as average");
        s.drop_mirror(2, "gone".into());
        s.state().mirrors.iter_mut().for_each(|m| m.active = 0);
        assert_eq!(picks(&s, 9), [8, 1, 0]);
    }

    #[test]
    fn bad_pieces_are_blamed_on_who_served_them() {
        let s = shared(3);
        let r = |a, b| ByteRange::new(a, b).unwrap();
        s.served(0, r(0, 100));
        s.served(1, r(100, 200));
        s.served(2, r(200, 300));
        s.blame(r(120, 130));
        assert!(s.state().mirrors[1].dropped.is_some(), "a single culprit goes at once");
        s.served(0, r(300, 400));
        s.served(2, r(400, 500));
        s.blame(r(350, 450));
        let alive = |s: &Shared| s.state().mirrors.iter().map(|m| m.dropped.is_none()).collect::<Vec<_>>();
        assert_eq!(alive(&s), [true, false, true], "shared blame is a strike");
        s.served(0, r(500, 600));
        s.served(2, r(550, 700));
        s.blame(r(560, 570));
        assert_eq!(alive(&s), [false, false, true], "the last mirror standing stays");
    }
}
