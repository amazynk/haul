//! Identifies a running download's bottleneck from engine and host measurements.

#![expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "rates are estimates"
)]

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use haul_engine::Throttle;
use haul_ipc::{Bottleneck, Diagnosis};
use haul_types::Rate;

/// How far back the history reaches.
const KEEP: Duration = Duration::from_secs(20);
/// Round trips at least this long slow every request down.
const FAR: Duration = Duration::from_millis(150);
/// Using at least this share of the measured link means the link is full.
const LINK_FULL: f64 = 0.85;
/// Time blocked on the disk, as a share of the last interval, that makes the disk the limit.
const DISK_BOUND: f64 = 0.3;
/// Slow connections dropped within `KEEP` that point to a lossy route.
const LOSSY_CULLS: usize = 3;

/// Which of Haul's limits held a task back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Held {
    /// The user's or a rule's limit (global, queue, host or task), or "finish by".
    Limit,
    /// Polite mode is backing off.
    Polite,
    /// Its weighted share of the queue.
    Share,
}

/// One task's measurements now.
#[derive(Debug, Clone, Default)]
pub(crate) struct Signals {
    pub(crate) rate: Rate,
    pub(crate) connections: usize,
    pub(crate) max_connections: usize,
    /// Each connection's rate.
    pub(crate) lanes: Vec<Rate>,
    pub(crate) throttle: Option<Throttle>,
    pub(crate) held: Option<Held>,
    /// Every download together, against the measured link capacity.
    pub(crate) total: Rate,
    pub(crate) link_capacity: Option<Rate>,
    pub(crate) rtt: Option<Duration>,
    /// Share of recent time connections waited for the disk.
    pub(crate) disk_wait: Option<f64>,
    /// Slow connections dropped recently.
    pub(crate) culls: usize,
}

/// Recent (time, rate, connections) samples of one task.
#[derive(Debug, Clone, Default)]
pub(crate) struct History {
    samples: VecDeque<(Instant, Rate, usize)>,
    /// The engine's running total of time spent waiting for the disk, when last seen.
    disk: Option<(Instant, Duration)>,
}

impl History {
    /// Share of connection time spent waiting for the disk since the last call.
    pub(crate) fn disk_share(&mut self, now: Instant, waited: Duration, connections: usize) -> Option<f64> {
        let last = self.disk.replace((now, waited));
        let (then, before) = last?;
        let span = now.duration_since(then).as_secs_f64() * connections.max(1) as f64;
        (span > 0.0).then(|| waited.saturating_sub(before).as_secs_f64() / span)
    }

    pub(crate) fn record(&mut self, now: Instant, rate: Rate, connections: usize) {
        while self.samples.front().is_some_and(|(t, ..)| now.duration_since(*t) > KEEP) {
            self.samples.pop_front();
        }
        self.samples.push_back((now, rate, connections));
    }

    pub(crate) fn clear(&mut self) {
        self.samples.clear();
        self.disk = None;
    }

    /// Average rate per connection count seen, fewest connections first.
    fn by_connections(&self) -> Vec<(usize, f64)> {
        let mut groups: Vec<(usize, f64, u32)> = Vec::new();
        // The first seconds at a count are ramping up, not representative.
        for (_, rate, n) in self.samples.iter().filter(|(_, r, n)| *n > 0 && r.0 > 0) {
            match groups.iter_mut().find(|g| g.0 == *n) {
                Some(g) => {
                    g.1 += rate.0 as f64;
                    g.2 += 1;
                }
                None => groups.push((*n, rate.0 as f64, 1)),
            }
        }
        let mut out: Vec<_> =
            groups.into_iter().filter(|g| g.2 >= 2).map(|(n, sum, k)| (n, sum / f64::from(k))).collect();
        out.sort_by_key(|g| g.0);
        out
    }
}

/// The verdict, most decisive first; `None` when nothing in particular holds the task back.
pub(crate) fn diagnose(s: &Signals, history: &History) -> Option<Diagnosis> {
    let rate = s.rate;
    let n = s.connections;
    if let Some(t) = s.throttle.filter(|t| t.resume_at.is_some()) {
        return Some(verdict(
            Bottleneck::Throttled,
            "The server asked Haul to slow down; it will try again shortly.".into(),
            format!("HTTP {} received {} times", t.status, t.hits),
        ));
    }
    if let Some(cap) = s.throttle.and_then(|t| t.cap) {
        return Some(verdict(
            Bottleneck::ServerConnections,
            format!("The server allows only {cap} connection{} at a time.", plural(cap)),
            format!("extra connections were refused; {} at {rate}", conns(n)),
        ));
    }
    match s.held {
        Some(Held::Polite) => {
            return Some(verdict(
                Bottleneck::Polite,
                "Slowed down so other apps on your network stay responsive.".into(),
                format!("polite mode is holding downloads to {rate}"),
            ));
        }
        Some(Held::Share) => {
            return Some(verdict(
                Bottleneck::Queue,
                "Downloads above it in the queue get most of the bandwidth.".into(),
                format!("weighted priority gives it {rate}"),
            ));
        }
        Some(Held::Limit) => {
            return Some(verdict(
                Bottleneck::OurLimit,
                "A speed limit set in Haul holds it back.".into(),
                format!("limited to about {rate}"),
            ));
        }
        None => {}
    }
    if let Some(wait) = s.disk_wait.filter(|&w| w >= DISK_BOUND) {
        return Some(verdict(
            Bottleneck::Disk,
            "The disk can't keep up with the network.".into(),
            format!("connections waited on writes {:.0}% of the time", wait * 100.0),
        ));
    }
    if let Some(link) = s.link_capacity.filter(|l| l.0 > 0 && s.total.0 as f64 >= l.0 as f64 * LINK_FULL) {
        return Some(verdict(
            Bottleneck::Link,
            "Your internet connection is the limit.".into(),
            format!("downloading at {} of a measured {link}", s.total),
        ));
    }
    if let Some(rtt) = s.rtt.filter(|r| *r >= FAR) {
        return Some(verdict(
            Bottleneck::Latency,
            "The server is far away, so each request takes a while.".into(),
            format!("round trip {} ms", rtt.as_millis()),
        ));
    }
    if s.culls >= LOSSY_CULLS {
        return Some(verdict(
            Bottleneck::Loss,
            "Connections keep stalling; the route to the server is unreliable.".into(),
            format!("{} slow connections replaced recently", s.culls),
        ));
    }
    server_side(s, history)
}

/// Per-connection or total caps, from how the rate followed the connection count.
fn server_side(s: &Signals, history: &History) -> Option<Diagnosis> {
    let groups = history.by_connections();
    let (&(fewest, low), &(most, high)) = (groups.first()?, groups.last()?);
    if most <= fewest {
        return per_connection_flat(s);
    }
    let per_low = low / fewest as f64;
    let per_high = high / most as f64;
    if high <= low * 1.15 {
        return Some(verdict(
            Bottleneck::ServerTotal,
            "The server sends no faster, however many connections Haul opens.".into(),
            format!("{} at {fewest} connections, {} at {most}", Rate(low as u64), Rate(high as u64)),
        ));
    }
    // Total grew in step with the connections: each one is capped.
    if per_high >= per_low * 0.8 && per_high <= per_low * 1.25 {
        return Some(per_connection(Rate(per_high as u64), s.connections, s.max_connections));
    }
    None
}

/// Connections all at the same modest rate with no other limit: a per-connection cap.
fn per_connection_flat(s: &Signals) -> Option<Diagnosis> {
    let lanes: Vec<f64> = s.lanes.iter().filter(|r| r.0 > 0).map(|r| r.0 as f64).collect();
    if lanes.len() < 2 || s.connections < s.max_connections {
        return None;
    }
    let mean = lanes.iter().sum::<f64>() / lanes.len() as f64;
    let spread = lanes.iter().map(|r| (r - mean).abs()).fold(0.0, f64::max) / mean;
    (spread < 0.25).then(|| per_connection(Rate(mean as u64), s.connections, s.max_connections))
}

fn per_connection(each: Rate, n: usize, max: usize) -> Diagnosis {
    let more = if n >= max { " Raise the connection limit for this host to go faster." } else { "" };
    verdict(
        Bottleneck::ServerPerConnection,
        format!("The server limits each connection to about {each}.{more}"),
        format!("{} of {max} allowed", conns(n)),
    )
}

fn verdict(bottleneck: Bottleneck, summary: String, details: String) -> Diagnosis {
    Diagnosis { bottleneck, summary, details }
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

fn conns(n: usize) -> String {
    format!("{n} connection{}", plural(n))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1_000_000;

    fn verdict_of(s: &Signals, h: &History) -> Option<Bottleneck> {
        diagnose(s, h).map(|d| d.bottleneck)
    }

    fn ramp(points: &[(usize, u64)]) -> History {
        let mut h = History::default();
        let t0 = Instant::now();
        let mut t = 0;
        for &(n, rate) in points {
            for _ in 0..3 {
                h.record(t0 + Duration::from_millis(t), Rate(rate), n);
                t += 500;
            }
        }
        h
    }

    #[test]
    fn caps_from_how_rate_follows_connections() {
        let s = Signals { connections: 8, max_connections: 16, ..Signals::default() };
        let linear = ramp(&[(2, 2 * MB), (4, 4 * MB), (8, 8 * MB)]);
        assert_eq!(verdict_of(&s, &linear), Some(Bottleneck::ServerPerConnection));
        let flat = ramp(&[(2, 5 * MB), (4, 5 * MB), (8, 5 * MB)]);
        assert_eq!(verdict_of(&s, &flat), Some(Bottleneck::ServerTotal));
        let scaling_badly = ramp(&[(2, 4 * MB), (8, 7 * MB)]);
        assert_eq!(verdict_of(&s, &scaling_badly), None);
    }

    #[test]
    fn flat_lanes_at_the_limit() {
        let s = Signals {
            connections: 4,
            max_connections: 4,
            lanes: vec![Rate(MB), Rate(MB + 50_000), Rate(MB - 30_000), Rate(MB)],
            ..Signals::default()
        };
        let d = diagnose(&s, &ramp(&[(4, 4 * MB)])).unwrap();
        assert_eq!(d.bottleneck, Bottleneck::ServerPerConnection);
        assert!(d.summary.contains("Raise the connection limit"), "{}", d.summary);
    }

    #[test]
    fn most_decisive_signal_wins() {
        let h = ramp(&[(2, 2 * MB), (4, 4 * MB)]);
        let base = Signals { connections: 4, max_connections: 16, ..Signals::default() };
        let throttled = Throttle { status: 429, cap: Some(2), hits: 3, resume_at: Some(Instant::now()) };
        let cases = [
            (
                Signals { throttle: Some(throttled), held: Some(Held::Limit), ..base.clone() },
                Bottleneck::Throttled,
            ),
            (
                Signals { throttle: Some(Throttle { resume_at: None, ..throttled }), ..base.clone() },
                Bottleneck::ServerConnections,
            ),
            (Signals { held: Some(Held::Limit), disk_wait: Some(0.9), ..base.clone() }, Bottleneck::OurLimit),
            (Signals { held: Some(Held::Polite), ..base.clone() }, Bottleneck::Polite),
            (Signals { held: Some(Held::Share), ..base.clone() }, Bottleneck::Queue),
            (
                Signals {
                    disk_wait: Some(0.5),
                    total: Rate(9 * MB),
                    link_capacity: Some(Rate(10 * MB)),
                    ..base.clone()
                },
                Bottleneck::Disk,
            ),
            (
                Signals {
                    total: Rate(9 * MB),
                    link_capacity: Some(Rate(10 * MB)),
                    rtt: Some(Duration::from_millis(300)),
                    ..base.clone()
                },
                Bottleneck::Link,
            ),
            (
                Signals {
                    total: Rate(5 * MB),
                    link_capacity: Some(Rate(10 * MB)),
                    rtt: Some(Duration::from_millis(300)),
                    ..base.clone()
                },
                Bottleneck::Latency,
            ),
            (Signals { culls: 4, rtt: Some(Duration::from_millis(20)), ..base.clone() }, Bottleneck::Loss),
            (Signals { disk_wait: Some(0.1), culls: 1, ..base.clone() }, Bottleneck::ServerPerConnection),
        ];
        for (signals, expected) in cases {
            assert_eq!(verdict_of(&signals, &h), Some(expected), "{signals:?}");
        }
    }

    #[test]
    fn history_forgets_old_samples() {
        let mut h = History::default();
        let t0 = Instant::now();
        h.record(t0, Rate(1), 1);
        h.record(t0 + KEEP + Duration::from_secs(1), Rate(2), 2);
        assert_eq!(h.samples.len(), 1);
    }
}
