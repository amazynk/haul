//! Recording a live stream: an HLS media playlist (with its separate audio playlist, if any) or
//! a dynamic DASH manifest is fetched again as its window moves, and new segments are appended
//! to each track's file until the stream ends, the duration asked for is reached, or the user
//! stops it. Each file only ever holds whole segments after its initialisation section, so a
//! recording stopped at any point plays; separate audio is muxed in at the end with ffmpeg.
//!
//! A live DASH stream can move on to another period (an advert, the next programme). When the
//! new period's tracks have the same codecs and byte-identical initialisation sections, its
//! segments are appended to the same files. Otherwise the recording carries on in a second set
//! of files (`name (1).mp4`): a second initialisation section in the middle of a file isn't
//! something players handle, so splitting is what keeps every file playable. The manifest's
//! `UTCTiming` corrects for the server's clock being off from this one.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering},
    time::{Duration, SystemTime},
};

use bytes::Bytes;
use futures_util::StreamExt;
use haul_types::ByteRange;
use tokio::io::AsyncWriteExt;
use url::Url;

use crate::{
    Error, MANIFEST_LIMIT, Meter, Outcome, Run, SEGMENT_LIMIT, dash, fetch, ffmpeg, growing,
    hls::{Key, Media, Segment},
    part, reserve,
};

/// Where recording starts: this many segments back from the live edge (RFC 8216 §6.3.3).
const EDGE: usize = 3;
/// Failed reloads in a row before the recording is saved as it is.
const RELOAD_ATTEMPTS: u32 = 5;
/// Reloads a segment that can't be fetched is tried on (it may not be there yet, if this
/// clock is ahead of the server's) before it's skipped.
const SEGMENT_ATTEMPTS: u32 = 3;
/// Segments skipped in a row before the recording is saved as it is.
const SKIPS: u32 = 5;

/// What's recorded and how to reload it.
pub(crate) enum Feed {
    /// Media playlists: the video's, then its separate audio's if any.
    Hls(Vec<(Url, Media)>),
    Dash(Box<DashFeed>),
}

/// A live MPD and where in it the recording is.
pub(crate) struct DashFeed {
    url: Url,
    /// Bandwidth of the video asked for, if any.
    variant: Option<u64>,
    /// The representations recorded (video, then audio), in `period`.
    picks: Vec<(&'static str, String)>,
    /// The manifest as last loaded.
    mpd: dash::Mpd,
    /// The period being recorded, and when it starts.
    period: (String, f64),
    /// Seconds the server's clock is ahead of this one (`UTCTiming`).
    offset: f64,
}

/// One track's segments as last loaded.
struct Window {
    role: &'static str,
    ext: &'static str,
    codecs: Option<String>,
    init: Option<(Url, Option<ByteRange>)>,
    /// Segments, `sequence` ordering them across reloads, with their start time when known.
    segments: Vec<(Segment, Option<f64>)>,
}

struct Loaded {
    windows: Vec<Window>,
    /// The stream won't grow any more.
    complete: bool,
    /// How often it changes, in seconds.
    period: f64,
    /// A later period that has started: once this one's segments are in, recording moves on.
    next: Option<Next>,
}

/// The period a live DASH stream moved on to, with the representations picked in it.
struct Next {
    period: (String, f64),
    picks: Vec<(&'static str, String)>,
    windows: Vec<Window>,
}

impl Feed {
    /// The best video (or the one with `variant` bandwidth) and the best audio of a live MPD,
    /// parsed with the server's clock `offset` seconds ahead of this one.
    pub(crate) fn dash(url: &Url, mpd: &dash::Mpd, variant: Option<u64>, offset: f64) -> Result<Self, Error> {
        let current = mpd
            .periods
            .iter()
            .find(|p| p.id == mpd.period)
            .ok_or_else(|| Error::Unsupported("nothing to record".into()))?;
        let picks = picks(current, variant, &[]);
        if picks.is_empty() {
            return Err(Error::Unsupported("nothing to record".into()));
        }
        Ok(Self::Dash(Box::new(DashFeed {
            url: url.clone(),
            variant,
            picks,
            mpd: mpd.clone(),
            period: (current.id.clone(), current.start),
            offset,
        })))
    }

    /// The segments available now, fetching the playlists or manifest again unless `first`.
    async fn load(&mut self, run: &Run<'_>, first: bool) -> Result<Loaded, Error> {
        match self {
            Self::Hls(lists) => {
                if !first {
                    for (url, media) in lists.iter_mut() {
                        *media = run.media_playlist(url).await?;
                    }
                }
                let windows = lists
                    .iter()
                    .zip(["video", "audio"])
                    .map(|((_, m), role)| Window {
                        role,
                        ext: if m.init.is_some() { "mp4" } else { "ts" },
                        codecs: None,
                        init: m.init.clone(),
                        segments: m.segments.iter().map(|s| (s.clone(), None)).collect(),
                    })
                    .collect();
                let complete = lists.iter().all(|(_, m)| !m.live);
                Ok(Loaded { windows, complete, period: lists[0].1.target_duration, next: None })
            }
            Self::Dash(feed) => {
                if !first {
                    feed.reload(run).await?;
                }
                feed.loaded()
            }
        }
    }

    /// Records `next`'s representations from now on.
    fn switch(&mut self, next: &Next) {
        if let Self::Dash(feed) = self {
            feed.period.clone_from(&next.period);
            feed.picks.clone_from(&next.picks);
        }
    }
}

impl DashFeed {
    async fn reload(&mut self, run: &Run<'_>) -> Result<(), Error> {
        let text = fetch::get(&run.pool, &self.url, None, MANIFEST_LIMIT).await?;
        let fetched = SystemTime::now();
        let text = String::from_utf8_lossy(&text);
        let mut fresh = dash::parse_at(&text, &self.url, dash::shifted(fetched, self.offset))?;
        // A `direct` time comes with every manifest, so the clock is checked again for free.
        if matches!(fresh.utc.first(), Some(dash::UtcTiming::Direct(_))) {
            let offset = dash::clock_offset(&fresh, &run.pool, fetched).await;
            if (offset - self.offset).abs() > 0.5 {
                self.offset = offset;
                fresh = dash::parse_at(&text, &self.url, dash::shifted(fetched, offset))?;
            }
        }
        self.mpd = fresh;
        Ok(())
    }

    fn loaded(&self) -> Result<Loaded, Error> {
        let mpd = &self.mpd;
        let periods = &mpd.periods;
        let at = periods.iter().position(|p| p.id == self.period.0);
        // Gone from the manifest (if this fell behind): whatever comes after it.
        let later = match at {
            Some(i) => periods.get(i + 1),
            None => periods.iter().find(|p| p.start > self.period.1),
        }
        .filter(|p| p.started);
        let mut windows = Vec::new();
        let mut gone = at.is_none();
        if let Some(i) = at {
            for (role, id) in &self.picks {
                match find(&periods[i], role, id) {
                    Some(rep) => windows.push(window(role, rep)?),
                    None => gone = true,
                }
            }
        }
        let next = match later {
            Some(p) => {
                let picks = picks(p, self.variant, &self.picks);
                let windows = picks
                    .iter()
                    .map(|(role, id)| window(role, find(p, role, id).ok_or_else(gone_error)?))
                    .collect::<Result<Vec<_>, Error>>()?;
                (!picks.is_empty()).then(|| Next { period: (p.id.clone(), p.start), picks, windows })
            }
            None => None,
        };
        if gone {
            windows.clear();
            if next.is_none() {
                tracing::info!("the live stream's tracks are gone; keeping what was recorded");
            }
        }
        let longest = windows
            .iter()
            .chain(next.iter().flat_map(|n| &n.windows))
            .flat_map(|w| w.segments.iter().map(|(s, _)| s.duration))
            .fold(0.0, f64::max);
        let period = mpd.update.map_or(longest, |d| d.as_secs_f64());
        let complete = (gone && next.is_none()) || mpd.complete();
        Ok(Loaded { windows, complete, period, next })
    }
}

fn gone_error() -> Error {
    Error::Unsupported("representation gone".into())
}

/// What to record in `period`: the same representations as `before` where it still has them,
/// else the best video (or the one with `variant` bandwidth) and the best audio.
fn picks(
    period: &dash::Period,
    variant: Option<u64>,
    before: &[(&'static str, String)],
) -> Vec<(&'static str, String)> {
    let same = |role: &str| {
        before.iter().find(|(r, _)| *r == role).and_then(|(r, id)| find(period, r, id)).map(|r| r.id.clone())
    };
    let mut picks = Vec::new();
    if let Some(v) = same("video").or_else(|| period.pick_video(variant).map(|v| v.id.clone())) {
        picks.push(("video", v));
    }
    if let Some(a) = same("audio").or_else(|| period.pick_audio().map(|a| a.id.clone())) {
        picks.push(("audio", a));
    }
    picks
}

fn window(role: &'static str, rep: &dash::Representation) -> Result<Window, Error> {
    let (init, segments) = dash::live_media(rep)?;
    let segments = segments
        .iter()
        .map(|s| {
            let segment = Segment {
                uri: s.url.clone(),
                range: s.range,
                key: Key::None,
                sequence: s.key,
                duration: s.duration,
            };
            (segment, Some(s.start))
        })
        .collect();
    Ok(Window { role, ext: rep.ext(), codecs: rep.codecs.clone(), init, segments })
}

fn find<'a>(period: &'a dash::Period, role: &str, id: &str) -> Option<&'a dash::Representation> {
    let reps = if role == "audio" { &period.audio } else { &period.video };
    reps.iter().find(|r| r.id == id)
}

/// One track's file and how far it's got.
struct Recording {
    role: &'static str,
    ext: &'static str,
    codecs: Option<String>,
    path: PathBuf,
    file: tokio::fs::File,
    /// Its initialisation section, to tell whether a new period's is the same.
    init: Option<Bytes>,
    /// The last segment appended (or skipped).
    last: Option<u64>,
    /// Its first segments come from a period that has just started: from the period's start
    /// rather than near the live edge.
    new_period: bool,
    /// Seconds of media.
    recorded: f64,
    bytes: u64,
    /// Times the next segment couldn't be fetched.
    failed: u32,
    /// Segments skipped in a row.
    skipped: u32,
}

/// The segments a track starts with: a few back from the live edge for the first track (or
/// all of them, at the start of a new period), and the rest lined up with where it starts, by
/// time or else by sequence number.
fn first_segments(
    window: &Window,
    anchor: Option<&(Segment, Option<f64>)>,
    new_period: bool,
) -> Vec<(Segment, Option<f64>)> {
    let segments = &window.segments;
    let from_edge = if new_period { 0 } else { segments.len().saturating_sub(EDGE) };
    let start = match anchor {
        None => from_edge,
        Some((_, Some(at))) if segments.iter().all(|(_, t)| t.is_some()) => segments
            .iter()
            .position(|(s, t)| t.is_some_and(|t| t + s.duration / 2.0 >= *at))
            .unwrap_or(from_edge),
        Some((first, _)) => {
            segments.iter().position(|(s, _)| s.sequence == first.sequence).unwrap_or(from_edge)
        }
    };
    segments[start..].to_vec()
}

/// Files of an earlier part of the recording, kept apart because the stream changed format.
struct Part {
    paths: Vec<PathBuf>,
    /// Bytes of segments in them.
    bytes: u64,
}

/// A recording under way.
struct Recorder<'r, 'a> {
    run: &'r Run<'a>,
    meter: Meter<'r>,
    tracks: Vec<Recording>,
    /// Earlier parts, oldest first.
    parts: Vec<Part>,
    /// Seconds of media in earlier parts.
    before: f64,
    keys: HashMap<Url, Bytes>,
    finish: tokio::sync::watch::Receiver<bool>,
    /// Seconds to record, if limited.
    limit: Option<f64>,
}

/// Why appending stopped early.
enum Halt {
    /// The user stopped the recording.
    Stopped,
    /// Too many segments in a row couldn't be fetched.
    GaveUp(Error),
}

/// A file for each of `windows`' tracks, named after `stem`, with its initialisation section
/// written; players are pointed at them.
async fn open_tracks(run: &Run<'_>, windows: &[Window], stem: &str) -> Result<Vec<Recording>, Error> {
    let job = run.job;
    let single = windows.len() == 1;
    job.growing.begin(
        windows
            .iter()
            .map(|w| growing::Plan {
                role: w.role,
                ext: w.ext,
                init: w.init.is_some(),
                durations: None,
                whole: false,
            })
            .collect(),
    );
    let mut tracks = Vec::new();
    for (i, w) in windows.iter().enumerate() {
        let name = if single { stem.to_owned() } else { format!("{stem}.{}", w.role) };
        let path = reserve(&job.dir, &name, w.ext, &run.cleanup)?;
        let mut file = tokio::fs::File::create(part(&path)).await?;
        job.growing.attach(i, &part(&path));
        let mut init = None;
        if let Some((uri, range)) = &w.init {
            let bytes = fetch::get(&run.pool, uri, *range, SEGMENT_LIMIT).await?;
            file.write_all(&bytes).await?;
            file.flush().await?;
            job.growing.init(i, bytes.len() as u64);
            init = Some(bytes);
        }
        tracks.push(Recording {
            role: w.role,
            ext: w.ext,
            codecs: w.codecs.clone(),
            path,
            file,
            init,
            last: None,
            new_period: false,
            recorded: 0.0,
            bytes: 0,
            failed: 0,
            skipped: 0,
        });
    }
    Ok(tracks)
}

impl<'r, 'a> Recorder<'r, 'a> {
    /// Each track's file, with its initialisation section written.
    async fn open(run: &'r Run<'a>, loaded: &Loaded, stem: &str) -> Result<Self, Error> {
        let tracks = open_tracks(run, &loaded.windows, stem).await?;
        let mut meter = Meter::new(run.progress, 0);
        meter.path(&tracks[0].path);
        Ok(Self {
            run,
            meter,
            tracks,
            parts: Vec::new(),
            before: 0.0,
            keys: HashMap::new(),
            finish: run.finish.clone(),
            limit: run.job.record_for.map(|d| d.as_secs_f64()),
        })
    }

    fn reached(&self, i: usize) -> bool {
        self.limit.is_some_and(|l| self.before + self.tracks[i].recorded >= l)
    }

    /// Every track has what its window lists (or as much as it was asked for).
    fn drained(&self, loaded: &Loaded) -> bool {
        self.tracks.iter().enumerate().all(|(i, t)| {
            let newest = loaded.windows.get(i).and_then(|w| w.segments.last());
            self.reached(i) || newest.is_none_or(|(s, _)| t.last.is_some_and(|l| l >= s.sequence))
        })
    }

    /// Moves on to the period `next`: into the same files if its tracks are the same, else
    /// into new ones (a new part of the recording).
    async fn carry_on(&mut self, next: &Next, stem: &str) -> Result<(), Error> {
        if self.fits(next).await? {
            tracing::info!("the live stream moved on to another period; recording on into the same file");
            for t in &mut self.tracks {
                t.last = None;
                t.new_period = true;
            }
            return Ok(());
        }
        tracing::info!(
            "the live stream moved on to a period in another format; recording on into a new file"
        );
        let name = format!("{stem} ({})", self.parts.len() + 2);
        let mut fresh = open_tracks(self.run, &next.windows, &name).await?;
        for t in &mut fresh {
            t.new_period = true;
        }
        let mut part = Part { paths: Vec::new(), bytes: 0 };
        for t in &mut self.tracks {
            t.file.sync_all().await?;
            part.paths.push(t.path.clone());
            part.bytes += t.bytes;
        }
        self.before += self.tracks.first().map_or(0.0, |t| t.recorded);
        self.parts.push(part);
        self.tracks = fresh;
        Ok(())
    }

    /// `next`'s tracks can be appended to these files: the same tracks, codecs and
    /// initialisation sections.
    async fn fits(&self, next: &Next) -> Result<bool, Error> {
        if self.tracks.len() != next.windows.len() {
            return Ok(false);
        }
        for (t, w) in self.tracks.iter().zip(&next.windows) {
            if t.role != w.role || t.ext != w.ext || t.codecs != w.codecs {
                return Ok(false);
            }
            let same = match (&t.init, &w.init) {
                (None, None) => true,
                (Some(ours), Some((uri, range))) => {
                    fetch::get(&self.run.pool, uri, *range, SEGMENT_LIMIT).await? == *ours
                }
                _ => false,
            };
            if !same {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Appends each track's new segments; true if there were any.
    async fn append_all(&mut self, loaded: &Loaded, hls: bool) -> Result<Result<bool, Halt>, Error> {
        let mut anchor = None;
        let mut grew = false;
        for (i, window) in loaded.windows.iter().enumerate().take(self.tracks.len()) {
            if self.reached(i) {
                continue;
            }
            let (last, new_period) = (self.tracks[i].last, self.tracks[i].new_period);
            let fresh = match last {
                Some(l) => window.segments.iter().filter(|(s, _)| s.sequence > l).cloned().collect(),
                None => first_segments(window, if i == 0 { None } else { anchor.as_ref() }, new_period),
            };
            if i == 0 && last.is_none() {
                anchor = fresh.first().cloned();
            }
            if let (Some(l), Some((first, _))) = (last, fresh.first())
                && first.sequence > l + 1
                && hls
            {
                tracing::warn!(missed = first.sequence - l - 1, "live window moved past segments");
            }
            grew |= !fresh.is_empty();
            let fresh: Vec<Segment> = fresh.into_iter().map(|(s, _)| s).collect();
            if let Err(halt) = self.append(i, fresh).await? {
                return Ok(Err(halt));
            }
        }
        Ok(Ok(grew))
    }

    /// Fetches `fresh` segments of track `i` and appends them in order.
    async fn append(&mut self, i: usize, fresh: Vec<Segment>) -> Result<Result<(), Halt>, Error> {
        let (run, job) = (self.run, self.run.job);
        let unknown: Vec<Segment> = fresh
            .iter()
            .filter(|s| matches!(&s.key, Key::Aes128 { uri, .. } if !self.keys.contains_key(uri)))
            .cloned()
            .collect();
        let found = run.keys(&unknown).await?;
        self.keys.extend(found.iter().map(|(k, v)| (k.clone(), v.clone())));
        self.meter.more(fresh.len());
        let mut data = run.fetch_all(fresh.clone(), Arc::new(self.keys.clone()), job.parallel);
        for segment in fresh {
            let next = tokio::select! {
                next = data.next() => next,
                _ = self.finish.wait_for(|&f| f) => return Ok(Err(Halt::Stopped)),
            };
            let Some(next) = next else { break };
            let before = self.before;
            let t = &mut self.tracks[i];
            match next {
                Ok(bytes) => {
                    t.file.write_all(&bytes).await?;
                    t.file.flush().await?;
                    t.last = Some(segment.sequence);
                    t.bytes += bytes.len() as u64;
                    t.recorded += segment.duration;
                    (t.failed, t.skipped) = (0, 0);
                    job.growing.segment(i, bytes.len() as u64, segment.duration);
                    if i == 0 {
                        self.meter.state.recorded = Some(Duration::from_secs_f64(before + t.recorded));
                    }
                    self.meter.segment(bytes.len() as u64);
                }
                Err(e) if t.failed + 1 < SEGMENT_ATTEMPTS => {
                    // Tried again (with those after it) once the stream has been reloaded.
                    tracing::debug!(error = %e, "a live segment isn't there yet");
                    t.failed += 1;
                    break;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "skipping a live segment");
                    t.last = Some(segment.sequence);
                    t.failed = 0;
                    t.skipped += 1;
                    if t.skipped >= SKIPS {
                        return Ok(Err(Halt::GaveUp(e)));
                    }
                }
            }
            if self.reached(i) {
                break;
            }
        }
        Ok(Ok(()))
    }

    /// Waits `wait`, then loads the stream again; `None` when the recording should end (stopped,
    /// or the stream is gone).
    async fn reload(&mut self, feed: &mut Feed, wait: Duration) -> Result<Option<Loaded>, Error> {
        let mut failures = 0;
        loop {
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                _ = self.finish.wait_for(|&f| f) => return Ok(None),
            }
            match feed.load(self.run, false).await {
                Ok(l) => return Ok(Some(l)),
                Err(Error::Drm(why)) => return Err(Error::Drm(why)),
                Err(e) if failures + 1 < RELOAD_ATTEMPTS => {
                    failures += 1;
                    tracing::debug!(error = %e, "reloading the live stream failed");
                }
                Err(e) => {
                    tracing::warn!(error = %e, "live stream gone; keeping what was recorded");
                    return Ok(None);
                }
            }
        }
    }
}

pub(crate) async fn record(
    run: &Run<'_>,
    mut feed: Feed,
    stem: &str,
    ffmpeg: Option<&Path>,
) -> Result<Outcome, Error> {
    run.recording.store(true, Ordering::Release);
    let hls = matches!(feed, Feed::Hls(_));
    let mut loaded = feed.load(run, true).await?;
    let mut rec = Recorder::open(run, &loaded, stem).await?;
    let mut gave_up = None;
    loop {
        let grew = match rec.append_all(&loaded, hls).await? {
            Ok(grew) => grew,
            Err(Halt::Stopped) => break,
            Err(Halt::GaveUp(e)) => {
                gave_up = Some(e);
                break;
            }
        };
        let all_reached = (0..rec.tracks.len()).all(|i| rec.reached(i));
        if all_reached || *rec.finish.borrow() {
            break;
        }
        // The stream moved on to its next period, and this one's segments are all in.
        if loaded.next.is_some() && rec.drained(&loaded) {
            let next = loaded.next.take().unwrap_or_else(|| unreachable!());
            if let Err(e) = rec.carry_on(&next, stem).await {
                tracing::warn!(error = %e, "couldn't follow the live stream into its next period");
                break;
            }
            feed.switch(&next);
            loaded.windows = next.windows;
            continue;
        }
        if loaded.complete {
            break;
        }
        // Reload after a target duration, or half that when nothing was new (RFC 8216 §6.3.4);
        // a DASH manifest after its minimumUpdatePeriod.
        let period = if grew { loaded.period } else { loaded.period / 2.0 };
        match rec.reload(&mut feed, Duration::from_secs_f64(period.clamp(0.5, 30.0))).await? {
            Some(l) => loaded = l,
            None => break,
        }
    }
    let mut bytes = 0;
    let mut paths = Vec::new();
    for t in &mut rec.tracks {
        t.file.sync_all().await?;
        bytes += t.bytes;
        paths.push(t.path.clone());
    }
    let mut parts = std::mem::take(&mut rec.parts);
    parts.push(Part { paths, bytes });
    let total: u64 = parts.iter().map(|p| p.bytes).sum();
    if let (Some(e), 0) = (gave_up, total) {
        return Err(e);
    }
    // A part that got no segments (stopped just after a change of format) isn't worth a file.
    if parts.len() > 1 {
        for p in parts.extract_if(.., |p| p.bytes == 0) {
            for path in &p.paths {
                let _ = tokio::fs::remove_file(part(path)).await;
            }
        }
    }
    let count = parts.len();
    let mut saved = Vec::new();
    let mut notes = Vec::new();
    for p in &parts {
        let (path, extra, note) = save_part(run, &p.paths, ffmpeg).await?;
        saved.push(path);
        saved.extend(extra);
        notes.extend(note);
    }
    if count > 1 {
        notes.push(format!("The stream changed format partway, so it was saved as {count} recordings"));
    }
    let path = saved.remove(0);
    let mut size = 0;
    for p in std::iter::once(&path).chain(&saved) {
        size += tokio::fs::metadata(p).await.map_or(0, |m| m.len());
    }
    let bytes = if size == 0 { total } else { size };
    Ok(Outcome { path, bytes, extra: saved, note: (!notes.is_empty()).then(|| notes.join("; ")) })
}

/// One part's track files saved: one as it is (or remuxed), two muxed (or kept apart).
async fn save_part(
    run: &Run<'_>,
    paths: &[PathBuf],
    ffmpeg: Option<&Path>,
) -> Result<(PathBuf, Vec<PathBuf>, Option<String>), Error> {
    let stem = |p: &Path| p.file_stem().map_or_else(String::new, |s| s.to_string_lossy().into_owned());
    if let [only] = paths {
        let ts = only.extension().is_some_and(|e| e == "ts");
        let remux = ts && run.job.wants_mp4();
        let (path, note) =
            save_recording(run, only, &stem(only), remux.then_some(ffmpeg).flatten(), ts).await?;
        return Ok((path, Vec::new(), note));
    }
    // `name.video.mp4` muxes into `name.mp4`.
    let video = stem(&paths[0]);
    let name = video.strip_suffix(".video").unwrap_or(&video).to_owned();
    save_tracks(run, paths, &name, ffmpeg).await
}

/// Moves the recording into place, remuxed to MP4 with `remux`.
async fn save_recording(
    run: &Run<'_>,
    out: &Path,
    stem: &str,
    remux: Option<&Path>,
    ts: bool,
) -> Result<(PathBuf, Option<String>), Error> {
    let Some(ffmpeg) = remux else {
        tokio::fs::rename(part(out), out).await?;
        let note =
            (ts && run.job.wants_mp4()).then(|| "Saved as .ts: install ffmpeg to get an .mp4".to_owned());
        return Ok((out.to_owned(), note));
    };
    let mp4 = reserve(&run.job.dir, stem, "mp4", &run.cleanup)?;
    if let Err(e) = ffmpeg::remux(ffmpeg, &part(out), &part(&mp4)).await {
        let _ = tokio::fs::remove_file(part(&mp4)).await;
        tokio::fs::rename(part(out), out).await?;
        return Ok((out.to_owned(), Some(format!("Kept as .ts: converting to .mp4 failed ({e})"))));
    }
    tokio::fs::rename(part(&mp4), &mp4).await?;
    tokio::fs::remove_file(part(out)).await?;
    Ok((mp4, None))
}

/// Video and separate audio muxed into one file; kept apart (and said so) without ffmpeg or if
/// muxing fails, so a recording is never lost.
async fn save_tracks(
    run: &Run<'_>,
    paths: &[PathBuf],
    stem: &str,
    ffmpeg: Option<&Path>,
) -> Result<(PathBuf, Vec<PathBuf>, Option<String>), Error> {
    let why = match ffmpeg {
        None => "install ffmpeg to get one file".to_owned(),
        Some(ffmpeg) => {
            let webm = paths.iter().any(|p| p.extension().is_some_and(|e| e == "webm"));
            let (ext, format) = if webm { ("mkv", "matroska") } else { ("mp4", "mp4") };
            let out = reserve(&run.job.dir, stem, ext, &run.cleanup)?;
            match ffmpeg::merge(ffmpeg, &part(&paths[0]), &part(&paths[1]), &part(&out), format).await {
                Ok(()) => {
                    tokio::fs::rename(part(&out), &out).await?;
                    for p in paths {
                        let _ = tokio::fs::remove_file(part(p)).await;
                    }
                    return Ok((out, Vec::new(), None));
                }
                Err(e) => {
                    let _ = tokio::fs::remove_file(part(&out)).await;
                    format!("muxing them failed ({e})")
                }
            }
        }
    };
    for p in paths {
        tokio::fs::rename(part(p), p).await?;
    }
    let note = format!("Video and audio are separate files: {why}");
    Ok((paths[0].clone(), paths[1..].to_vec(), Some(note)))
}
