use std::{
    fmt, io,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use bytes::Bytes;
use haul_types::{ByteRange, Checksum, RangeSet, Rate};
use tokio::{
    sync::watch,
    task::{JoinError, JoinSet, spawn_blocking},
    time::{MissedTickBehavior, interval},
};

use crate::{
    journal::{Checkpoint, Journal},
    limit::Limiter,
    meter::Meter,
    pieces::{PieceCheck, PieceError, Pieces},
    ramp::{Ramp, RampConfig, Sample},
    scheduler::{ConnId, Cull, Policy, Scheduler, SegmentView},
    sink::{Sink, Target, part_path},
    source::{Body, Connection, Probe, SendSource, SourceError, Span, Validator},
    stream::Playhead,
    verify::{Frontier, Hasher},
};

const TICK: Duration = Duration::from_millis(100);
/// On stop, connections get this long to hand their buffered bytes to the writer.
const STOP_GRACE: Duration = Duration::from_secs(5);
/// After the last wanted byte, how long to wait for the response to end so the connection can
/// be reused; a server that keeps it open costs a reconnect instead of a hang.
const END_GRACE: Duration = Duration::from_secs(2);
/// Less progress than this between failures doesn't start a fresh failure count, so a server
/// that trickles a few bytes before each stall still gets given up on.
const PROGRESS_FLOOR: u64 = 64 << 10;
/// While someone streams the file, bytes reach the disk in batches this small.
const STREAM_BUFFER: usize = 64 << 10;

#[derive(Debug, Clone)]
pub struct Options {
    /// Connection count to start from, e.g. the best one learned for this host.
    pub seed_connections: usize,
    pub max_connections: usize,
    /// Known link capacity; keeps the controller from adding useless connections.
    pub link_capacity: Option<Rate>,
    pub policy: Policy,
    pub ramp: RampConfig,
    /// Bytes buffered per connection before each disk write.
    pub write_buffer: usize,
    /// Progress is recorded this often (cheap: no fsync).
    pub checkpoint_every: Duration,
    /// Data is forced to disk this often, bounding what a power cut can lose.
    pub sync_every: Duration,
    /// Identifies the current OS boot; written-but-unsynced bytes are trusted on resume only
    /// within the same boot. `None` trusts synced bytes only.
    pub boot_id: Option<String>,
    /// Consecutive failures without progress before giving up.
    pub max_failures: u32,
    /// A request that delivers nothing for this long is abandoned and retried.
    pub stall_timeout: Duration,
    /// Let the controller choose the connection count (otherwise use `seed_connections`).
    pub adaptive: bool,
    /// Longer `Retry-After` requests fail the download instead of waiting.
    pub max_wait: Duration,
    /// Shared bandwidth limit; unlimited by default.
    pub limiter: Limiter,
    /// Lets the file be read while it downloads; a reader's position is fetched first.
    pub playhead: Option<Playhead>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            seed_connections: 4,
            max_connections: 16,
            link_capacity: None,
            policy: Policy::default(),
            ramp: RampConfig::default(),
            // Still few writes (4 k per GiB), and fewer receive buffers held in memory.
            write_buffer: 256 << 10,
            checkpoint_every: Duration::from_secs(1),
            sync_every: Duration::from_secs(30),
            boot_id: None,
            max_failures: 8,
            stall_timeout: Duration::from_secs(20),
            adaptive: true,
            max_wait: Duration::from_secs(600),
            limiter: Limiter::default(),
            playhead: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Progress {
    pub size: Option<u64>,
    pub done: u64,
    pub rate: Rate,
    pub connections: usize,
    pub segments: Vec<SegmentView>,
    pub throttle: Option<Throttle>,
    /// Destination file, once the probe has named it.
    pub path: Option<PathBuf>,
    /// e.g. "HTTP/2", from the most recent connection.
    pub protocol: Option<&'static str>,
    /// Connections recently dropped for being slow, oldest first.
    pub culls: Vec<Cull>,
    /// Fastest request round trip: an RTT estimate.
    pub rtt: Option<Duration>,
    /// Time connections have spent waiting for the disk writer, in total.
    pub disk_wait: Duration,
}

/// The server pushing back with 429 or 503.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Throttle {
    pub status: u16,
    /// Most connections it tolerated, if it refused extra ones while others worked.
    pub cap: Option<usize>,
    /// Times it pushed back.
    pub hits: u32,
    /// New requests wait until then, when it asked for a pause or refused everything.
    pub resume_at: Option<Instant>,
}

impl Throttle {
    fn hit(slot: &mut Option<Self>, status: u16, cap: Option<usize>, resume_at: Option<Instant>) -> Self {
        let t = slot.get_or_insert(Self { status, cap, hits: 0, resume_at: None });
        let cap = match (t.cap, cap) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        *t = Self { status, cap, hits: t.hits + 1, resume_at };
        *t
    }

    /// Drops a pause that has passed.
    fn at(self, now: Instant) -> Self {
        Self { resume_at: self.resume_at.filter(|&t| t > now), ..self }
    }
}

#[derive(Debug, Clone)]
pub struct Outcome {
    pub probe: Probe,
    /// Bytes transferred by this run.
    pub bytes: u64,
    /// Bytes already present from an earlier run.
    pub resumed: u64,
    pub elapsed: Duration,
    pub peak_connections: usize,
    pub throttle: Option<Throttle>,
    /// Final file, unless the target was `Discard`.
    pub path: Option<PathBuf>,
    /// The checksum the file was verified against.
    pub verified: Option<Checksum>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Source(#[from] SourceError),
    #[error("disk: {0}")]
    Disk(#[from] io::Error),
    #[error("stopped")]
    Stopped,
    #[error("checksum mismatch")]
    ChecksumMismatch,
    #[error("internal: {0}")]
    Internal(String),
}

impl Error {
    /// Might succeed if the whole download is tried again later.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Source(e) => e.is_transient() || matches!(e, SourceError::Throttled { .. }),
            Self::Disk(_) | Self::Stopped | Self::ChecksumMismatch | Self::Internal(_) => false,
        }
    }

    /// How long the server asked to be left alone.
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Source(SourceError::Throttled { retry_after, .. }) => *retry_after,
            _ => None,
        }
    }
}

type StopSignal = Pin<Box<dyn Future<Output = ()> + Send>>;

/// One file download. Configure, then `run`.
pub struct Download<S> {
    source: Arc<S>,
    target: Target,
    journal: Option<(Arc<dyn Journal>, String)>,
    options: Options,
    progress: Option<watch::Sender<Progress>>,
    stop: Option<StopSignal>,
    checksum: Option<Checksum>,
    pieces: Option<Pieces>,
}

impl<S> fmt::Debug for Download<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Download")
            .field("target", &self.target)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl<S: SendSource> Download<S> {
    pub fn new(source: Arc<S>, target: Target) -> Self {
        Self {
            source,
            target,
            journal: None,
            options: Options::default(),
            progress: None,
            stop: None,
            checksum: None,
            pieces: None,
        }
    }

    /// Checks each piece as it's written; a piece that fails is fetched again, and the source
    /// is told who to blame (see [`Source::reject`](crate::Source::reject)).
    #[must_use]
    pub fn pieces(mut self, pieces: Option<Pieces>) -> Self {
        self.pieces = pieces;
        self
    }

    /// Verifies the finished file; otherwise a digest the server advertises is used, if any.
    #[must_use]
    pub fn checksum(mut self, checksum: Option<Checksum>) -> Self {
        self.checksum = checksum;
        self
    }

    #[must_use]
    pub fn journal(mut self, journal: Arc<dyn Journal>, key: impl Into<String>) -> Self {
        self.journal = Some((journal, key.into()));
        self
    }

    #[must_use]
    pub fn options(mut self, options: Options) -> Self {
        self.options = options;
        self
    }

    #[must_use]
    pub fn progress(mut self, tx: watch::Sender<Progress>) -> Self {
        self.progress = Some(tx);
        self
    }

    /// Saves progress and returns `Error::Stopped` when `signal` completes.
    #[must_use]
    pub fn stop_when(mut self, signal: impl Future<Output = ()> + Send + 'static) -> Self {
        self.stop = Some(Box::pin(signal));
        self
    }

    pub async fn run(mut self) -> Result<Outcome, Error> {
        let started = Instant::now();
        let (probe, conn, throttle) = Box::pin(self.probe()).await?;
        self.checksum = self.checksum.take().or_else(|| self.source.checksum());
        let playhead = self.options.playhead.clone();
        // Boxed: the transfer state machines are large and callers shouldn't carry them inline.
        let outcome = match probe.size {
            Some(size) if probe.ranges && size > 0 => {
                Box::pin(self.ranged(probe, conn, size, started, throttle)).await
            }
            _ => Box::pin(self.single(probe, conn, started)).await,
        };
        if let Some(playhead) = playhead {
            playhead.end(outcome.as_ref().ok().and_then(|o| o.path.clone()));
        }
        let mut outcome = outcome?;
        outcome.throttle = outcome.throttle.or(throttle).map(|t| t.at(Instant::now()));
        Ok(outcome)
    }

    /// Probes, waiting out rate limits the way the server asks.
    async fn probe(&mut self) -> Result<(Probe, S::Conn, Option<Throttle>), Error> {
        let mut failures = Failures::default();
        let mut throttle = None;
        loop {
            match stalls(self.options.stall_timeout, self.source.probe()).await {
                Err(e @ SourceError::Throttled { status, retry_after }) => {
                    let now = Instant::now();
                    let count = failures.record(0, now, retry_after, false);
                    if count > self.options.max_failures || retry_after > Some(self.options.max_wait) {
                        return Err(e.into());
                    }
                    let t = Throttle::hit(&mut throttle, status, None, Some(failures.retry_at));
                    tracing::warn!(status, ?retry_after, attempt = count, "server refused; waiting");
                    self.send(Progress { throttle: Some(t), ..Progress::default() });
                    let wait = tokio::time::sleep_until(failures.retry_at.into());
                    match self.stop.as_mut() {
                        Some(stop) => tokio::select! {
                            () = stop => return Err(Error::Stopped),
                            () = wait => {}
                        },
                        None => wait.await,
                    }
                }
                other => return other.map(|(p, c)| (p, c, throttle)).map_err(Error::from),
            }
        }
    }

    async fn ranged(
        mut self,
        probe: Probe,
        conn: S::Conn,
        size: u64,
        started: Instant,
        throttle: Option<Throttle>,
    ) -> Result<Outcome, Error> {
        let (sink, checkpoint) = self.open(&probe, conn.protocol()).await?;
        let written = checkpoint
            .as_ref()
            .map_or_else(RangeSet::new, |cp| cp.trusted(self.options.boot_id.as_deref()).clone());
        let resumed = written.covered();
        let synced = checkpoint.map_or_else(RangeSet::new, |cp| cp.synced);
        if let Some(playhead) = &self.options.playhead {
            playhead.begin(sink.path().map(part_path), Some(size), written.clone());
        }
        let shared = Arc::new(Shared {
            source: Arc::clone(&self.source),
            sink,
            validator: probe.validator.clone(),
            write_buffer: self.options.write_buffer,
            stall: self.options.stall_timeout,
            limiter: self.options.limiter.clone(),
            playhead: self.options.playhead.clone(),
            stopping: watch::Sender::new(false),
            state: Mutex::new(State {
                sched: Scheduler::new(written.gaps(ByteRange::up_to(size)), self.options.policy.clone()),
                written,
                synced,
                disk_error: None,
                rtt: None,
                disk_wait: Duration::ZERO,
                protocol: conn.protocol(),
            }),
        });

        let mut stop = self.stop.take().unwrap_or_else(|| Box::pin(std::future::pending()));
        let mut checks = self.checks(&shared.sink, size);
        let mut pool = Pool::new(&self.options, Arc::clone(&shared), conn);
        pool.throttle = throttle;
        let mut schedule = CheckpointSchedule::new(&self.options);
        let mut ticker = interval(TICK);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

        let result = loop {
            tokio::select! {
                () = &mut stop => break Err(Error::Stopped),
                _ = ticker.tick() => {
                    let now = Instant::now();
                    pool.resize(self.options.link_capacity, now);
                    if let Some(e) = shared.state().disk_error.take() {
                        break Err(e.into());
                    }
                    if let Some(durable) = schedule.due(now)
                        && let Err(e) = self.checkpoint(&shared, &probe, size, durable).await
                    {
                        break Err(e);
                    }
                    self.publish(&shared, size, pool.throttle);
                    if let Err(e) = checks.advance(&shared).await {
                        break Err(e);
                    }
                }
                Some(joined) = pool.workers.join_next() => {
                    if let Err(e) = pool.exited(joined) {
                        break Err(e);
                    }
                    if pool.workers.is_empty() && shared.state().sched.is_complete() {
                        match settle(&shared, checks.pieces.as_mut()).await {
                            Ok(true) => break Ok(()),
                            Ok(false) => {}
                            Err(e) => break Err(e),
                        }
                    }
                }
            }
        };

        if let Err(e) = result {
            pool.wind_down().await;
            let saved = async {
                shared.sink.drain().await?;
                self.checkpoint(&shared, &probe, size, true).await
            };
            if let Err(cp) = saved.await {
                tracing::warn!(error = %cp, "could not save progress");
            }
            return Err(e);
        }
        self.publish(&shared, size, pool.throttle);
        let (path, verified) = self.finish_ranged(&shared, &probe, size, checks.frontier).await?;
        Ok(Outcome {
            probe,
            bytes: size - resumed,
            resumed,
            elapsed: started.elapsed(),
            peak_connections: pool.peak,
            throttle: pool.throttle,
            path,
            verified,
        })
    }

    /// Keep verified bytes available for retry if an exact destination was taken during the transfer.
    async fn finish_ranged(
        &mut self,
        shared: &Shared<S>,
        probe: &Probe,
        size: u64,
        frontier: Option<Frontier>,
    ) -> Result<(Option<PathBuf>, Option<Checksum>), Error> {
        let verified = verify_complete(shared, size, frontier).await;
        if matches!(verified, Err(Error::ChecksumMismatch)) {
            self.forget().await;
        }
        let verified = verified?.then(|| self.checksum.clone()).flatten();
        let path = match shared.sink.finish().await {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                self.checkpoint(shared, probe, size, true).await?;
                return Err(e.into());
            }
            result => result?,
        };
        self.forget().await;
        Ok((path, verified))
    }

    /// Servers without range support (or unknown size): one stream, no resume.
    async fn single(mut self, probe: Probe, conn: S::Conn, started: Instant) -> Result<Outcome, Error> {
        let (sink, _) = self.open(&probe, conn.protocol()).await?;
        let playhead = self.options.playhead.clone();
        if let Some(playhead) = &playhead {
            playhead.begin(sink.path().map(part_path), probe.size, RangeSet::new());
        }
        let mut stop = self.stop.take().unwrap_or_else(|| Box::pin(std::future::pending()));
        let mut conn = Some(conn);
        let mut stall = StallTimer::new(self.options.stall_timeout);
        let limiter = self.options.limiter.clone();
        let mut body = stalls(stall.limit, open(&*self.source, &mut conn, Span::Whole, None)).await?;
        let protocol = conn.as_ref().and_then(Connection::protocol);
        let mut pending = Pending::new(0, self.options.write_buffer);
        let mut hasher = self.checksum.as_ref().map(|c| Hasher::new(c.algo));
        let mut meter = Meter::new(Instant::now());
        let mut published = Instant::now();
        let failed = Arc::new(Mutex::new(None));
        let write = async |pending: &mut Pending| -> Result<(), Error> {
            let Some((offset, data, len)) = pending.take() else { return Ok(()) };
            let failed = Arc::clone(&failed);
            let (playhead, range) = (playhead.clone(), ByteRange::new(offset, offset + len as u64));
            let done = Box::new(move |r: io::Result<()>| match r {
                Ok(()) => {
                    if let (Some(p), Some(range)) = (playhead, range) {
                        p.wrote(range);
                    }
                }
                Err(e) => {
                    failed.lock().unwrap_or_else(PoisonError::into_inner).get_or_insert(e);
                }
            });
            Ok(sink.write_at(offset, data, done).await?)
        };
        loop {
            let Some(chunk) = stall.read(&mut body, stop.as_mut()).await else {
                return Err(Error::Stopped);
            };
            let Some(chunk) = chunk? else { break };
            let (now, len) = (Instant::now(), chunk.len());
            meter.record(len as u64, now);
            if let Some(h) = &mut hasher {
                h.update(&chunk);
            }
            if playhead.as_ref().is_some_and(Playhead::active) {
                pending.limit = pending.limit.min(STREAM_BUFFER);
            }
            if pending.push(chunk) {
                write(&mut pending).await?;
            }
            tokio::select! {
                biased;
                () = &mut stop => return Err(Error::Stopped),
                () = limiter.acquire(len) => {}
            }
            if now.duration_since(published) >= TICK {
                published = now;
                self.send(Progress {
                    size: probe.size,
                    done: meter.total(),
                    rate: meter.rate(),
                    connections: 1,
                    path: sink.path().map(Path::to_owned),
                    protocol,
                    ..Progress::default()
                });
            }
        }
        write(&mut pending).await?;
        let bytes = meter.total();
        if probe.size.is_some_and(|size| bytes < size) {
            return Err(SourceError::Truncated.into());
        }
        let verified = match (hasher, &self.checksum) {
            (Some(h), Some(sum)) => {
                if !sum.matches(&h.finish()) {
                    return Err(Error::ChecksumMismatch);
                }
                Some(sum.clone())
            }
            _ => None,
        };
        sink.drain().await?;
        if let Some(e) = failed.lock().unwrap_or_else(PoisonError::into_inner).take() {
            return Err(e.into());
        }
        let path = sink.finish().await?;
        Ok(Outcome {
            probe,
            bytes,
            resumed: 0,
            elapsed: started.elapsed(),
            peak_connections: 1,
            throttle: None,
            path,
            verified,
        })
    }

    /// Checks need the part file to read back.
    fn checks(&mut self, sink: &Sink, size: u64) -> Checks {
        let Some(dest) = sink.path() else { return Checks { frontier: None, pieces: None } };
        Checks {
            frontier: self.checksum.clone().map(|sum| Frontier::new(sum, &part_path(dest))),
            pieces: self.pieces.take().and_then(|p| PieceCheck::new(p, &part_path(dest), size)),
        }
    }

    // The async helpers take `&mut self`: the stop signal isn't `Sync`, so holding `&self` across
    // an await would make `run` impossible to spawn.

    /// A remote validator identifies the source; the open file and its length identify the saved bytes.
    async fn open(
        &mut self,
        probe: &Probe,
        protocol: Option<&'static str>,
    ) -> Result<(Sink, Option<Checkpoint>), Error> {
        let (target, journal, boot_id) =
            (self.target.clone(), self.journal.clone(), self.options.boot_id.clone());
        let remote = probe.clone();
        let (sink, checkpoint) = spawn_blocking(move || -> io::Result<_> {
            let saved = journal.as_ref().map(|(j, key)| j.load(key)).transpose()?.flatten();
            let local = saved.as_ref().and_then(|cp| cp.file.as_ref());
            let Some(part) = target.open(remote.filename.as_deref(), local)? else {
                return Ok((Sink::Discard, None));
            };
            let had_checkpoint = saved.is_some();
            let matching = saved.filter(|cp| {
                remote.ranges
                    && Some(cp.size) == remote.size
                    && cp.size == part.len
                    && remote.validator.as_ref() == Some(&cp.validator)
                    && cp.file.is_some()
                    && cp.file == part.binding
            });
            if matching.is_none()
                && let Some((journal, key)) = &journal
            {
                // Invalidate old ranges before reinitializing the file, including if we crash before the first tick.
                if let (true, Some(size), Some(validator), Some(file)) =
                    (remote.ranges, remote.size, remote.validator, part.binding.clone())
                    && size > 0
                {
                    journal.save(
                        key,
                        &Checkpoint {
                            url: remote.url,
                            size,
                            validator,
                            file: Some(file),
                            boot_id,
                            written: RangeSet::new(),
                            synced: RangeSet::new(),
                        },
                    )?;
                } else if had_checkpoint {
                    journal.remove(key)?;
                }
            }
            let sink = part.start(remote.size, matching.is_some())?;
            Ok((sink, matching))
        })
        .await
        .map_err(|e| Error::Internal(e.to_string()))??;
        self.send(Progress {
            size: probe.size,
            path: sink.path().map(Path::to_owned),
            protocol,
            ..Progress::default()
        });
        Ok((sink, checkpoint))
    }

    /// Records progress; `durable` first forces written data to disk.
    async fn checkpoint(
        &mut self,
        shared: &Shared<S>,
        probe: &Probe,
        size: u64,
        durable: bool,
    ) -> Result<(), Error> {
        let (Some(file), Some((journal, key)), Some(validator)) =
            (shared.sink.binding(), &self.journal, &probe.validator)
        else {
            return Ok(());
        };
        // Snapshot before syncing, so everything in the snapshot is on disk once the sync returns.
        let (written, synced) = {
            let state = shared.state();
            (state.written.clone(), state.synced.clone())
        };
        // Without a boot ID only synced bytes survive a restart. Make the first progress usable.
        let first =
            self.options.boot_id.is_none() && synced.ranges().is_empty() && !written.ranges().is_empty();
        let synced = if durable || first {
            shared.sink.sync().await?;
            shared.state().synced = written.clone();
            written.clone()
        } else {
            synced
        };
        let checkpoint = Checkpoint {
            url: probe.url.clone(),
            size,
            validator: validator.clone(),
            written,
            synced,
            boot_id: self.options.boot_id.clone(),
            file: Some(file.clone()),
        };
        let (journal, key) = (Arc::clone(journal), key.clone());
        spawn_blocking(move || journal.save(&key, &checkpoint))
            .await
            .map_err(|e| Error::Internal(e.to_string()))??;
        Ok(())
    }

    async fn forget(&mut self) {
        let Some((journal, key)) = self.journal.clone() else { return };
        if let Ok(Err(e)) = spawn_blocking(move || journal.remove(&key)).await {
            tracing::warn!(error = %e, "could not clear checkpoint");
        }
    }

    fn publish(&self, shared: &Shared<S>, size: u64, throttle: Option<Throttle>) {
        let progress = {
            let st = shared.state();
            Progress {
                size: Some(size),
                done: size - st.sched.remaining(),
                rate: st.sched.rate(),
                connections: st.sched.active(),
                segments: st.sched.segments(),
                throttle: throttle.map(|t| t.at(Instant::now())),
                path: shared.sink.path().map(Path::to_owned),
                protocol: st.protocol,
                culls: st.sched.culls().to_vec(),
                rtt: st.rtt,
                disk_wait: st.disk_wait,
            }
        };
        self.send(progress);
    }

    fn send(&self, progress: Progress) {
        if let Some(tx) = &self.progress {
            tx.send_replace(progress);
        }
    }
}

/// The connection workers of one ranged download, sized by the controller.
struct Pool<S: SendSource> {
    shared: Arc<Shared<S>>,
    workers: JoinSet<Result<(), Error>>,
    ramp: Ramp,
    failures: Failures,
    max_failures: u32,
    max_wait: Duration,
    next_id: ConnId,
    peak: usize,
    throttle: Option<Throttle>,
}

impl<S: SendSource> Pool<S> {
    fn new(opts: &Options, shared: Arc<Shared<S>>, first: S::Conn) -> Self {
        let ramp = if opts.adaptive {
            Ramp::new(opts.seed_connections, opts.max_connections, opts.ramp.clone())
        } else {
            Ramp::fixed(opts.seed_connections)
        };
        let mut pool = Self {
            shared,
            workers: JoinSet::new(),
            ramp,
            failures: Failures::default(),
            max_failures: opts.max_failures,
            max_wait: opts.max_wait,
            next_id: 0,
            peak: 1,
            throttle: None,
        };
        pool.spawn(Some(first));
        pool
    }

    fn resize(&mut self, link: Option<Rate>, now: Instant) {
        let wanted =
            if now < self.failures.retry_at { 0 } else { control(&self.shared, &mut self.ramp, link, now) };
        for _ in 0..wanted {
            self.spawn(None);
        }
        self.peak = self.peak.max(self.shared.state().sched.active());
    }

    /// Asks every connection to stop and hand over its buffered bytes, aborting stragglers.
    async fn wind_down(&mut self) {
        self.shared.stopping.send_replace(true);
        let all = async { while self.workers.join_next().await.is_some() {} };
        if tokio::time::timeout(STOP_GRACE, all).await.is_err() {
            tracing::debug!("connections slow to stop; aborting");
        }
        self.workers.shutdown().await;
    }

    /// Handles a finished worker; an error means the download should stop.
    fn exited(&mut self, joined: Result<Result<(), Error>, JoinError>) -> Result<(), Error> {
        let outcome = joined.unwrap_or_else(|e| Err(Error::Internal(e.to_string())));
        let (received, working) = {
            let st = self.shared.state();
            (st.sched.received(), st.sched.active())
        };
        match outcome {
            Ok(()) => Ok(()),
            Err(Error::Source(e @ SourceError::Throttled { status, retry_after })) => {
                tracing::debug!(status, ?retry_after, working, "server throttled; capping connections");
                let now = Instant::now();
                self.ramp.throttled(working, now);
                // Back off when asked to, or when nothing at all is getting through.
                let mut resume_at = None;
                if retry_after.is_some() || working == 0 {
                    let count = self.failures.record(received, now, retry_after, true);
                    if count > self.max_failures || retry_after > Some(self.max_wait) {
                        return Err(e.into());
                    }
                    self.failures.report(&e);
                    resume_at = Some(self.failures.retry_at);
                }
                Throttle::hit(&mut self.throttle, status, (working > 0).then_some(working), resume_at);
                Ok(())
            }
            Err(Error::Source(e)) if e.is_transient() => {
                tracing::debug!(error = %e, "connection failed");
                // Connections cut together (a server dropping them all) are one failure, not one each.
                if self.failures.record(received, Instant::now(), None, true) > self.max_failures {
                    return Err(e.into());
                }
                self.failures.report(&e);
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    fn spawn(&mut self, conn: Option<S::Conn>) {
        let id = self.next_id;
        self.next_id += 1;
        self.shared.state().sched.join(id, Instant::now());
        let shared = Arc::clone(&self.shared);
        self.workers.spawn(async move {
            let result = work(&shared, id, conn).await;
            shared.state().sched.release(id);
            result
        });
    }
}

/// Frequent cheap checkpoints, occasional durable ones.
struct CheckpointSchedule {
    every: Duration,
    sync_every: Duration,
    last: Instant,
    last_sync: Instant,
}

impl CheckpointSchedule {
    fn new(opts: &Options) -> Self {
        let now = Instant::now();
        Self { every: opts.checkpoint_every, sync_every: opts.sync_every, last: now, last_sync: now }
    }

    /// `Some(durable)` when a checkpoint is due.
    fn due(&mut self, now: Instant) -> Option<bool> {
        if now.duration_since(self.last) < self.every {
            return None;
        }
        self.last = now;
        let durable = now.duration_since(self.last_sync) >= self.sync_every;
        if durable {
            self.last_sync = now;
        }
        Some(durable)
    }
}

/// Integrity checks that follow the download: piece hashes, and the whole-file hash.
struct Checks {
    frontier: Option<Frontier>,
    pieces: Option<PieceCheck>,
}

impl Checks {
    async fn advance<S: SendSource>(&mut self, shared: &Shared<S>) -> Result<(), Error> {
        if let Some(check) = &mut self.pieces {
            let written = shared.state().written.clone();
            requeue(shared, check.advance(&written).await?);
        }
        if let Some(frontier) = &mut self.frontier {
            let mut written = shared.state().written.contiguous_end(0);
            if let Some(check) = &self.pieces {
                // Bytes are hashed only once their piece is known good.
                written = written.min(check.verified_end());
            }
            frontier.advance(written).await?;
        }
        Ok(())
    }
}

/// Once every byte is written, checks the pieces not yet verified. False if some failed and
/// were queued again.
async fn settle<S: SendSource>(shared: &Shared<S>, pieces: Option<&mut PieceCheck>) -> Result<bool, Error> {
    let Some(check) = pieces else { return Ok(true) };
    shared.sink.drain().await?;
    let written = shared.state().written.clone();
    let bad = check.finish(&written).await?;
    let settled = bad.is_empty();
    requeue(shared, bad);
    Ok(settled)
}

/// Forgets bytes that failed verification and fetches them again.
fn requeue<S: SendSource>(shared: &Shared<S>, bad: Vec<ByteRange>) {
    for range in bad {
        shared.source.reject(range);
        let mut st = shared.state();
        st.written.remove(range);
        st.synced.remove(range);
        st.sched.add_work(range);
    }
}

impl From<PieceError> for Error {
    fn from(e: PieceError) -> Self {
        match e {
            PieceError::Io(e) => Self::Disk(e),
            PieceError::Hopeless(_) => Self::ChecksumMismatch,
        }
    }
}

/// Checks that every byte landed and matches the checksum before the file can be published.
async fn verify_complete<S>(
    shared: &Shared<S>,
    size: u64,
    frontier: Option<Frontier>,
) -> Result<bool, Error> {
    shared.sink.drain().await?;
    {
        let mut st = shared.state();
        if let Some(e) = st.disk_error.take() {
            return Err(e.into());
        }
        let written = st.written.covered();
        if written != size {
            return Err(Error::Internal(format!("{written} of {size} bytes written")));
        }
    }
    let verified = frontier.is_some();
    if let Some(frontier) = frontier
        && !frontier.finish(size).await?
    {
        return Err(Error::ChecksumMismatch);
    }
    Ok(verified)
}

/// Lets the controller resize the pool; returns how many connections to open.
fn control<S>(shared: &Shared<S>, ramp: &mut Ramp, link: Option<Rate>, now: Instant) -> usize {
    let limited = shared.limiter.limiting();
    let mut st = shared.state();
    st.sched.tick(now);
    if limited {
        // Connections are slow because we hold them back, not because of their route.
        st.sched.forgive_slow();
    } else {
        st.sched.drop_trickling(now);
    }
    let sample = Sample {
        active: st.sched.active(),
        received: st.sched.received(),
        can_grow: st.sched.has_spare_work(),
        warm: st.sched.all_warm(now),
        link,
        rtt: st.rtt,
        limited,
    };
    if let Some(playhead) = &shared.playhead {
        st.sched.focus(playhead.position());
    }
    let target = ramp.update(sample, now);
    while st.sched.active() > target && st.sched.retire_slowest().is_some() {}
    if st.sched.has_spare_work() { target.saturating_sub(st.sched.active()) } else { 0 }
}

struct Shared<S> {
    source: Arc<S>,
    sink: Sink,
    validator: Option<Validator>,
    write_buffer: usize,
    stall: Duration,
    limiter: Limiter,
    playhead: Option<Playhead>,
    /// Set when the download stops: connections flush what they hold and exit.
    stopping: watch::Sender<bool>,
    state: Mutex<State>,
}

struct State {
    sched: Scheduler,
    /// Bytes handed to the OS.
    written: RangeSet,
    /// Bytes forced to disk.
    synced: RangeSet,
    disk_error: Option<io::Error>,
    /// Fastest request round trip on an open connection: an RTT estimate.
    rtt: Option<Duration>,
    /// Time connections waited for room in the writer's queue.
    disk_wait: Duration,
    protocol: Option<&'static str>,
}

impl<S> Shared<S> {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Queues a connection's buffered bytes; they count as written once the OS has them.
async fn flush<S: SendSource>(shared: &Arc<Shared<S>>, pending: &mut Pending) -> Result<(), Error> {
    let Some((offset, data, len)) = pending.take() else { return Ok(()) };
    let Some(range) = ByteRange::new(offset, offset + len as u64) else { return Ok(()) };
    let on_written = Arc::clone(shared);
    let done = Box::new(move |result: io::Result<()>| {
        let mut st = on_written.state();
        match result {
            Ok(()) => {
                st.written.insert(range);
                if let Some(playhead) = &on_written.playhead {
                    playhead.wrote(range);
                }
            }
            Err(e) => {
                st.disk_error.get_or_insert(e);
            }
        }
    });
    let asked = Instant::now();
    let queued = shared.sink.write_at(offset, data, done).await;
    let waited = asked.elapsed();
    if waited >= Duration::from_millis(1) {
        shared.state().disk_wait += waited;
    }
    Ok(queued?)
}

async fn work<S: SendSource>(
    shared: &Arc<Shared<S>>,
    id: ConnId,
    mut conn: Option<S::Conn>,
) -> Result<(), Error> {
    let mut served = false;
    let mut stop = shared.stopping.subscribe();
    loop {
        let next = {
            let mut st = shared.state();
            if let Some(playhead) = &shared.playhead {
                st.sched.focus(playhead.position());
            }
            st.sched.assign(id, Instant::now())
        };
        let Some(range) = next else { return Ok(()) };
        let asked = Instant::now();
        let reused = conn.is_some();
        let mut body = tokio::select! {
            () = stopping(&mut stop) => return Ok(()),
            body = open_retrying(shared, &mut conn, range, served) => body?,
        };
        let ttfb = asked.elapsed();
        {
            let mut st = shared.state();
            if reused {
                st.rtt = Some(st.rtt.map_or(ttfb, |r| r.min(ttfb)));
            }
            st.protocol = conn.as_ref().and_then(Connection::protocol).or(st.protocol);
        }
        if !transfer(shared, id, &mut body, range, &mut stop).await? {
            return Ok(());
        }
        tracing::trace!(id, ?range, ?ttfb, took = ?asked.elapsed(), "request done");
        served = true;
    }
}

/// A slot that was already transferring may hit a 503 on reconnect because the server hasn't
/// noticed its previous socket closing; that's retried rather than treated as a limit.
async fn open_retrying<S: SendSource>(
    shared: &Shared<S>,
    conn: &mut Option<S::Conn>,
    range: ByteRange,
    served: bool,
) -> Result<<S::Conn as Connection>::Body, SourceError> {
    let mut delay = Duration::from_millis(100);
    for _ in 0..3 {
        match stalls(shared.stall, open(&*shared.source, conn, Span::Range(range), shared.validator.as_ref()))
            .await
        {
            Err(SourceError::Throttled { retry_after: None, .. }) if served => {
                *conn = None;
                tokio::time::sleep(delay).await;
                delay *= 2;
            }
            other => return other,
        }
    }
    stalls(shared.stall, open(&*shared.source, conn, Span::Range(range), shared.validator.as_ref())).await
}

/// Fails with `Stalled` if `work` doesn't finish within `limit`.
async fn stalls<T>(
    limit: Duration,
    work: impl Future<Output = Result<T, SourceError>>,
) -> Result<T, SourceError> {
    tokio::time::timeout(limit, work).await.unwrap_or(Err(SourceError::Stalled))
}

/// Fetches on the existing connection, reconnecting once if it was closed.
async fn open<S: SendSource>(
    source: &S,
    conn: &mut Option<S::Conn>,
    span: Span,
    validator: Option<&Validator>,
) -> Result<<S::Conn as Connection>::Body, SourceError> {
    if let Some(c) = conn.as_mut() {
        match c.fetch(span, validator).await {
            Err(SourceError::Closed) => {}
            other => return other,
        }
    }
    conn.insert(source.connect().await?).fetch(span, validator).await
}

/// Resolves once the download is stopping.
async fn stopping(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|&s| s).await;
}

/// Reads one response into the file; false when it ended early because the download is stopping.
/// Whatever was received is written either way, so progress shown is progress kept.
async fn transfer<S, B>(
    shared: &Arc<Shared<S>>,
    id: ConnId,
    body: &mut B,
    range: ByteRange,
    stop: &mut watch::Receiver<bool>,
) -> Result<bool, Error>
where
    S: SendSource,
    B: Body<chunk(..): Send>,
{
    let mut pending = Pending::new(range.start(), shared.write_buffer);
    // One stop future and one stall timer for the whole response, not one of each per chunk:
    // registering and cancelling a timer for every read was a visible share of the CPU.
    let stopped = stopping(stop);
    tokio::pin!(stopped);
    let mut stall = StallTimer::new(shared.stall);
    let outcome = loop {
        let chunk = match stall.read(body, stopped.as_mut()).await {
            None => break Ok(false),
            Some(Ok(Some(chunk))) => chunk,
            Some(Ok(None)) => break Err(SourceError::Truncated),
            Some(Err(e)) => break Err(e),
        };
        let grant = shared.state().sched.advance(id, chunk.len(), Instant::now());
        if shared.playhead.as_ref().is_some_and(Playhead::active) {
            pending.limit = pending.limit.min(STREAM_BUFFER);
        }
        if pending.push(chunk.slice(..grant.len)) {
            flush(shared, &mut pending).await?;
        }
        tokio::select! {
            biased;
            () = &mut stopped => break Ok(false),
            () = shared.limiter.acquire(grant.len) => {}
        }
        let reached_end = grant.offset + grant.len as u64 == range.end();
        if grant.stop || reached_end {
            if reached_end && grant.len == chunk.len() {
                // Reading the end of the response lets the connection be reused.
                let _ = tokio::time::timeout(END_GRACE.min(shared.stall), body.chunk()).await;
            }
            break Ok(true);
        }
    };
    flush(shared, &mut pending).await?;
    Ok(outcome?)
}

/// `tokio::time::timeout` around each read of a response, with one timer for all of them: the
/// timer only moves when it fires before the current read has waited the full limit.
struct StallTimer {
    limit: Duration,
    /// When the current read started waiting.
    since: tokio::time::Instant,
    sleep: Pin<Box<tokio::time::Sleep>>,
}

impl StallTimer {
    fn new(limit: Duration) -> Self {
        Self { limit, since: tokio::time::Instant::now(), sleep: Box::pin(tokio::time::sleep(limit)) }
    }

    /// The next chunk of `body`, or `None` if `stop` completes first. A read that waits the full
    /// limit fails with `Stalled`.
    async fn read<B, F>(
        &mut self,
        body: &mut B,
        mut stop: Pin<&mut F>,
    ) -> Option<Result<Option<Bytes>, SourceError>>
    where
        B: Body<chunk(..): Send>,
        F: Future<Output = ()> + ?Sized,
    {
        self.since = tokio::time::Instant::now();
        let next = body.chunk();
        tokio::pin!(next);
        loop {
            tokio::select! {
                biased;
                () = &mut stop => return None,
                chunk = &mut next => return Some(chunk),
                () = self.sleep.as_mut() => {}
            }
            if self.expired() {
                return Some(Err(SourceError::Stalled));
            }
        }
    }

    /// After the timer fired: true if the current read has waited the full limit; otherwise
    /// the timer is moved to when it will have.
    fn expired(&mut self) -> bool {
        let deadline = self.since + self.limit;
        if tokio::time::Instant::now() >= deadline {
            return true;
        }
        self.sleep.as_mut().reset(deadline);
        false
    }
}

/// Gathers one connection's contiguous chunks into large positional writes. The chunks are the
/// receive buffers themselves: nothing is copied before the write.
struct Pending {
    offset: u64,
    chunks: Vec<Bytes>,
    len: usize,
    limit: usize,
}

impl Pending {
    fn new(offset: u64, limit: usize) -> Self {
        Self { offset, chunks: Vec::new(), len: 0, limit }
    }

    /// Returns true when the batch should be flushed.
    fn push(&mut self, data: Bytes) -> bool {
        if !data.is_empty() {
            self.len += data.len();
            self.chunks.push(data);
        }
        self.len >= self.limit
    }

    /// The batch, its file offset and length, leaving the batch empty.
    fn take(&mut self) -> Option<(u64, Vec<Bytes>, usize)> {
        if self.len == 0 {
            return None;
        }
        let (offset, len) = (self.offset, std::mem::take(&mut self.len));
        self.offset += len as u64;
        // The next batch likely has as many chunks; sized now, it doesn't regrow chunk by chunk.
        let next = Vec::with_capacity(self.chunks.len());
        Some((offset, std::mem::replace(&mut self.chunks, next), len))
    }
}

/// Consecutive rounds of failure without progress, with exponential backoff.
#[derive(Debug)]
struct Failures {
    count: u32,
    progress_mark: u64,
    retry_at: Instant,
    reported: u32,
}

impl Default for Failures {
    fn default() -> Self {
        Self { count: 0, progress_mark: 0, retry_at: Instant::now(), reported: 0 }
    }
}

impl Failures {
    /// Counts a failure and schedules the retry: `wait` if the server named one, else backoff.
    /// With `grouped`, failures while already backing off count once: connections refused
    /// together are one refusal.
    fn record(&mut self, received: u64, now: Instant, wait: Option<Duration>, grouped: bool) -> u32 {
        if received >= self.progress_mark.saturating_add(PROGRESS_FLOOR) {
            self.count = 0;
            self.reported = 0;
            self.progress_mark = received;
        }
        if !grouped || now >= self.retry_at {
            self.count += 1;
        }
        let at = now + wait.unwrap_or(Duration::from_millis(100 << self.count.min(7)));
        self.retry_at = if now >= self.retry_at { at } else { self.retry_at.max(at) };
        self.count
    }

    /// Says once per round, from the second in a row, that the download is stuck and retrying.
    fn report(&mut self, error: &SourceError) {
        if self.count >= 2 && self.count != self.reported {
            self.reported = self.count;
            let wait = self.retry_at.saturating_duration_since(Instant::now());
            tracing::warn!(%error, attempt = self.count, retry_in = ?wait, "no progress; retrying");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connections_cut_together_back_off_once() {
        let mut failures = Failures::default();
        let now = Instant::now();
        // Eight connections dropped at the same moment, after the download made progress.
        for _ in 0..8 {
            failures.record(8 << 20, now, None, true);
        }
        assert_eq!(failures.count, 1);
        assert!(failures.retry_at <= now + Duration::from_millis(200));
        // Still failing after the wait counts again.
        let later = failures.retry_at;
        assert_eq!(failures.record(8 << 20, later, None, true), 2);
    }
}
