//! Built-in speed test: latency, then download throughput with one connection and with the
//! connection controller's best count. The result is the link capacity downloads ramp against.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use haul_types::{ByteRange, Rate};
use tokio::{
    sync::watch,
    task::JoinHandle,
    time::{MissedTickBehavior, interval},
};

use crate::{
    ramp::{Ramp, RampConfig, Sample},
    source::{Body, Connection, SendSource, Source, SourceError, Span},
};

#[derive(Debug, Clone)]
pub struct SpeedTestConfig {
    pub single: Duration,
    pub multi: Duration,
    pub max_connections: usize,
    pub latency_samples: usize,
    pub ramp: RampConfig,
}

impl Default for SpeedTestConfig {
    fn default() -> Self {
        Self {
            single: Duration::from_secs(4),
            multi: Duration::from_secs(10),
            max_connections: 16,
            latency_samples: 5,
            ramp: RampConfig {
                warm: Duration::from_millis(400),
                window: Duration::from_millis(800),
                ..RampConfig::default()
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeedPhase {
    Latency,
    Single,
    Multi,
}

#[derive(Debug, Clone, Copy)]
pub struct SpeedProgress {
    pub phase: SpeedPhase,
    pub rate: Rate,
    pub connections: usize,
}

#[derive(Debug, Clone)]
pub struct SpeedReport {
    pub idle_latency: Duration,
    /// Latency while the link is saturated; a large increase means bufferbloat.
    pub loaded_latency: Option<Duration>,
    pub single: Rate,
    pub multi: Rate,
    pub connections: usize,
}

pub async fn run<S: SendSource>(
    source: Arc<S>,
    cfg: SpeedTestConfig,
    progress: Option<watch::Sender<SpeedProgress>>,
) -> Result<SpeedReport, SourceError> {
    let report = |phase, rate, connections| {
        if let Some(tx) = &progress {
            tx.send_replace(SpeedProgress { phase, rate, connections });
        }
    };
    report(SpeedPhase::Latency, Rate(0), 0);
    let idle_latency = latency(&*source, cfg.latency_samples).await?;

    let single =
        measure(&source, None, cfg.single, &|rate, n| report(SpeedPhase::Single, rate, n), None).await?;
    // Connected before the link is loaded, so only the request is timed under load.
    let pinger = source.connect().await?;
    let ramp = Ramp::new(2, cfg.max_connections, cfg.ramp.clone());
    let mut loaded = None;
    let multi = measure(
        &source,
        Some(ramp),
        cfg.multi,
        &|rate, n| report(SpeedPhase::Multi, rate, n),
        Some((pinger, &mut loaded)),
    )
    .await?;

    Ok(SpeedReport {
        idle_latency,
        loaded_latency: loaded,
        single: single.0,
        multi: multi.0.max(single.0),
        connections: if multi.0 > single.0 { multi.1 } else { 1 },
    })
}

/// Median request round trip, excluding connection setup.
pub async fn latency<S: Source>(source: &S, samples: usize) -> Result<Duration, SourceError> {
    ping(&mut source.connect().await?, samples).await
}

/// Median time to fetch one byte on `conn`. Stops early if the connection can't be reused.
async fn ping<C: Connection>(conn: &mut C, samples: usize) -> Result<Duration, SourceError> {
    let mut times = Vec::with_capacity(samples);
    for _ in 0..samples.max(1) {
        let started = Instant::now();
        match conn.fetch(Span::Range(ByteRange::up_to(1)), None).await {
            Ok(mut body) => {
                while body.chunk().await?.is_some() {}
                times.push(started.elapsed());
            }
            // An ignored range or a 429 is still a full round trip; the connection is spent after.
            Err(SourceError::RangeIgnored | SourceError::Throttled { .. }) => {
                times.push(started.elapsed());
                break;
            }
            Err(e) if times.is_empty() => return Err(e),
            Err(_) => break,
        }
    }
    times.sort_unstable();
    Ok(times[times.len() / 2])
}

/// Streams the whole resource repeatedly on N connections and reports the steady-state rate.
async fn measure<S: SendSource>(
    source: &Arc<S>,
    mut ramp: Option<Ramp>,
    duration: Duration,
    report: &impl Fn(Rate, usize),
    loaded_latency: Option<(S::Conn, &mut Option<Duration>)>,
) -> Result<(Rate, usize), SourceError> {
    let (mut pinger, loaded_slot) = loaded_latency.map_or((None, None), |(c, slot)| (Some(c), Some(slot)));
    let counter = Arc::new(AtomicU64::new(0));
    let mut streams: Vec<JoinHandle<Result<(), SourceError>>> = Vec::new();
    let mut ticker = interval(Duration::from_millis(100));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let started = Instant::now();
    let mut samples = Vec::new();
    let mut probe: Option<JoinHandle<Result<Duration, SourceError>>> = None;
    let mut failures = 0;

    while started.elapsed() < duration {
        ticker.tick().await;
        let now = Instant::now();
        let received = counter.load(Ordering::Relaxed);
        samples.push((now, received));
        let finished: Vec<_> = streams.extract_if(.., |s| s.is_finished()).collect();
        for finished in finished {
            if let Ok(Err(e)) = finished.await {
                failures += 1;
                if let (SourceError::Throttled { .. }, Some(r)) = (&e, ramp.as_mut()) {
                    r.throttled(streams.len().max(1), now);
                } else if failures > 8 && received == 0 {
                    return Err(e);
                }
            }
        }
        let target = ramp.as_mut().map_or(1, |r| {
            r.update(
                Sample {
                    active: streams.len(),
                    received,
                    can_grow: true,
                    warm: false,
                    link: None,
                    rtt: None,
                    limited: false,
                },
                now,
            )
        });
        while streams.len() < target {
            streams.push(tokio::spawn(stream(Arc::clone(source), Arc::clone(&counter))));
        }
        streams.drain(target.min(streams.len())..).for_each(|s| s.abort());
        if now.duration_since(started) >= duration / 2
            && let Some(mut conn) = pinger.take()
        {
            probe = Some(tokio::spawn(async move { ping(&mut conn, 3).await }));
        }
        report(window_rate(&samples, Duration::from_secs(1)), streams.len());
    }
    streams.iter().for_each(JoinHandle::abort);
    if let (Some(slot), Some(probe)) = (loaded_slot, probe) {
        *slot = tokio::time::timeout(Duration::from_secs(2), probe).await.ok().and_then(|r| r.ok()?.ok());
    }
    let connections = ramp.as_ref().map_or(1, Ramp::best);
    Ok((steady_rate(&samples), connections))
}

/// Fetches the resource back to back on one connection, reconnecting only when it closes.
async fn stream<S: SendSource>(source: Arc<S>, counter: Arc<AtomicU64>) -> Result<(), SourceError> {
    let mut conn = source.connect().await?;
    loop {
        let mut body = match conn.fetch(Span::Whole, None).await {
            Err(SourceError::Closed) => {
                conn = source.connect().await?;
                conn.fetch(Span::Whole, None).await?
            }
            other => other?,
        };
        while let Some(chunk) = body.chunk().await? {
            counter.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        }
    }
}

/// Average over the second half, after ramp-up.
fn steady_rate(samples: &[(Instant, u64)]) -> Rate {
    let (Some(first), Some(last)) = (samples.first(), samples.last()) else { return Rate(0) };
    let mid = first.0 + last.0.duration_since(first.0) / 2;
    let from = samples.iter().find(|(t, _)| *t >= mid).unwrap_or(first);
    Rate::measured(last.1 - from.1, last.0.duration_since(from.0))
}

fn window_rate(samples: &[(Instant, u64)], window: Duration) -> Rate {
    let Some(last) = samples.last() else { return Rate(0) };
    let from = samples.iter().find(|(t, _)| last.0.duration_since(*t) <= window).unwrap_or(last);
    Rate::measured(last.1 - from.1, last.0.duration_since(from.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steady_rate_ignores_ramp_up() {
        let t0 = Instant::now();
        let samples: Vec<_> = (0..=10)
            .map(|i| {
                let bytes = if i <= 5 { i * 100 } else { 500 + (i - 5) * 1000 };
                (t0 + Duration::from_secs(i), bytes)
            })
            .collect();
        assert_eq!(steady_rate(&samples), Rate(1000));
    }
}
