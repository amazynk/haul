//! Streaming video for Haul. HLS and DASH segments are fetched in parallel over pooled
//! haul-http connections, decrypted when they use clear-key AES-128, and joined in order;
//! separate audio is muxed with `ffmpeg` when it's installed (never re-encoding). Live HLS
//! and DASH are recorded until stopped. Unfinished downloads resume from their last saved
//! segment. Pages are resolved by `yt-dlp` when it's installed. [`serve`] plays files while they
//! download, and [`growing`] plays segmented video before it's saved.
//! DRM-protected streams are refused, never circumvented.

#![forbid(unsafe_code)]

mod crypto;
pub mod dash;
mod fetch;
pub mod ffmpeg;
pub mod growing;
pub mod hls;
mod live;
pub mod managed;
pub mod player;
pub mod policy;
mod resume;
pub mod serve;
pub mod ytdlp;

use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use futures_util::{StreamExt, stream};
pub use growing::{Growing, GrowingStream, View};
pub use haul_engine::SourceError;
use haul_http::{HttpConfig, HttpPool};
use haul_types::Rate;
pub use haul_types::StreamFormat;
pub use resume::remove as remove_partial;
use tokio::{
    io::{AsyncSeekExt, AsyncWriteExt},
    sync::watch,
};
use url::Url;

use crate::{
    hls::{Key, Media, Playlist},
    resume::{Saved, Saver, TrackState},
};

const MANIFEST_LIMIT: usize = 8 << 20;
const SEGMENT_LIMIT: usize = 512 << 20;
/// A track that's one file fetched whole is written as it arrives, so it may be large.
const WHOLE_LIMIT: u64 = 1 << 40;
const KEY_LIMIT: usize = 64;
/// On stop, a download gets this long to save where it got to.
const STOP_GRACE: Duration = Duration::from_secs(3);

/// `Failed` reason when a page needs yt-dlp and it isn't installed.
pub const NO_YTDLP: &str = "this page needs yt-dlp, which isn't installed";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("this video is DRM-protected ({0}); Haul doesn't download protected streams")]
    Drm(String),
    #[error("{0}")]
    Unsupported(String),
    #[error("{1} ({0})")]
    Http(String, #[source] SourceError),
    #[error("disk: {0}")]
    Io(#[from] io::Error),
    #[error("{0} needs ffmpeg, which isn't installed")]
    NeedsFfmpeg(&'static str),
    #[error("ffmpeg failed: {0}")]
    Ffmpeg(String),
    #[error("{NO_YTDLP}")]
    NoYtdlp,
    #[error("yt-dlp: {0}")]
    Ytdlp(String),
    #[error("stopped")]
    Stopped,
}

impl Error {
    /// Might work if tried again later; what was downloaded is kept for that.
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Http(_, e) if e.is_transient() || matches!(e, SourceError::Throttled { .. }))
    }
}

/// One video to download.
#[derive(Debug, Clone)]
pub struct Job {
    /// Manifest URL, or a page for `StreamFormat::Page`.
    pub url: String,
    pub format: StreamFormat,
    /// Peak bandwidth of the variant to fetch; the best when `None`.
    pub variant: Option<u64>,
    /// Carries the browser's headers (cookies, referer).
    pub http: HttpConfig,
    /// The same headers, for yt-dlp.
    pub headers: Vec<(String, String)>,
    pub dir: PathBuf,
    /// Preferred file name; its extension is replaced by the container's. An `.mp4` name asks
    /// for MPEG-TS to be remuxed into MP4 (when ffmpeg is installed).
    pub name: Option<String>,
    /// Segments fetched at once.
    pub parallel: usize,
    /// `None` finds `ffmpeg` on PATH; a path that isn't a file means none.
    pub ffmpeg: Option<PathBuf>,
    /// `None` finds `yt-dlp` on PATH; a path that isn't a file means none.
    pub ytdlp: Option<PathBuf>,
    /// yt-dlp format id for a page; its best when `None`.
    pub format_id: Option<String>,
    /// A live stream stops recording after this much video; when stopped otherwise.
    pub record_for: Option<Duration>,
    /// An earlier, unfinished run's file ([`Progress::path`]): carry on from where it stopped.
    pub resume: Option<PathBuf>,
    /// Progress for a page that resolves to a single HTTP file.
    pub file_journal: Option<(Arc<dyn haul_engine::Journal>, String)>,
    /// Where segments are published as they land, for playing before the file is saved.
    pub growing: Growing,
}

impl Job {
    pub fn new(url: impl Into<String>, format: StreamFormat, dir: impl Into<PathBuf>) -> Self {
        Self {
            url: url.into(),
            format,
            variant: None,
            http: HttpConfig::default(),
            headers: Vec::new(),
            dir: dir.into(),
            name: None,
            parallel: 6,
            ffmpeg: None,
            ytdlp: None,
            format_id: None,
            record_for: None,
            resume: None,
            file_journal: None,
            growing: Growing::new(),
        }
    }

    fn ffmpeg(&self) -> Option<PathBuf> {
        match &self.ffmpeg {
            Some(path) => Some(path.clone()).filter(|p| p.is_file()),
            None => ffmpeg::find(),
        }
    }

    fn wants_mp4(&self) -> bool {
        self.name
            .as_deref()
            .and_then(|n| Path::new(n).extension())
            .is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Progress {
    pub done: u64,
    /// Total bytes, extrapolated from the segments so far.
    pub estimate: Option<u64>,
    pub rate: Rate,
    pub segments: u32,
    pub segments_done: u32,
    /// Final file, once chosen.
    pub path: Option<PathBuf>,
    /// Recording a live stream: video so far.
    pub recorded: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub path: PathBuf,
    pub bytes: u64,
    /// Other files the user needs (audio kept apart when ffmpeg is missing).
    pub extra: Vec<PathBuf>,
    /// Something the user should know about the result.
    pub note: Option<String>,
}

/// What one run shares with its parts.
struct Run<'a> {
    job: &'a Job,
    progress: &'a watch::Sender<Progress>,
    cleanup: Cleanup,
    pool: HttpPool,
    /// Set while recording live: a stop then ends the recording and keeps it.
    recording: AtomicBool,
    /// Set on stop: segment downloads save their progress and end; a recording finishes.
    finish: watch::Receiver<bool>,
}

/// Downloads `job`, reporting to `progress`, until done or `stop` completes. A stop keeps what
/// was downloaded for [`Job::resume`]; a live recording is finished and kept instead.
pub async fn download(
    job: Job,
    progress: watch::Sender<Progress>,
    stop: impl Future<Output = ()> + Send,
) -> Result<Outcome, Error> {
    let (finish_tx, finish) = watch::channel(false);
    let run = Run {
        job: &job,
        progress: &progress,
        cleanup: Cleanup::default(),
        pool: HttpPool::new(job.http.clone()),
        recording: AtomicBool::new(false),
        finish,
    };
    let result = {
        let work = run.run();
        tokio::pin!(work, stop);
        tokio::select! {
            result = &mut work => result,
            () = &mut stop => {
                finish_tx.send_replace(true);
                if run.recording.load(Ordering::Acquire) {
                    work.await
                } else {
                    match tokio::time::timeout(STOP_GRACE, work).await {
                        Ok(Ok(outcome)) => Ok(outcome),
                        _ => Err(Error::Stopped),
                    }
                }
            }
        }
    };
    job.growing.end();
    match &result {
        Err(Error::Stopped) => run.cleanup.forget(),
        Err(e) if e.is_transient() => run.cleanup.forget(),
        Err(_) => run.cleanup.remove_all(),
        Ok(_) => {}
    }
    result
}

/// What a manifest link offers, before downloading it.
#[derive(Debug, Clone, PartialEq)]
pub struct Probe {
    pub format: StreamFormat,
    /// A live stream: recorded until it ends, it's stopped or [`Job::record_for`] is up.
    pub live: bool,
    /// Seconds, on demand.
    pub duration: Option<f64>,
    /// The video variants to choose from ([`Job::variant`]), best last; empty when there's one.
    pub variants: Vec<ProbeVariant>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeVariant {
    /// Peak bits per second, as [`Job::variant`] takes it.
    pub bandwidth: u64,
    pub resolution: Option<(u32, u32)>,
}

/// Looks at an HLS playlist or DASH manifest: whether it's live, how long it is and which
/// variants it has. An HLS master playlist's best variant is fetched to tell if it's live.
pub async fn probe(url: &str, http: HttpConfig) -> Result<Probe, Error> {
    let url = Url::parse(url).map_err(|e| Error::Unsupported(format!("invalid URL: {e}")))?;
    let pool = HttpPool::new(http);
    let text = fetch::get(&pool, &url, None, MANIFEST_LIMIT).await?;
    let text = String::from_utf8_lossy(&text);
    let order = |v: &mut Vec<ProbeVariant>| {
        v.sort_by_key(|v| (v.resolution.map_or(0, |(w, h)| w * h), v.bandwidth));
        v.dedup();
    };
    if looks_like_mpd(&text) {
        let mpd = dash::parse(&text, &url)?;
        let mut variants: Vec<ProbeVariant> = mpd
            .video
            .iter()
            .map(|r| ProbeVariant { bandwidth: r.bandwidth, resolution: r.resolution })
            .collect();
        order(&mut variants);
        return Ok(Probe {
            format: StreamFormat::Dash,
            live: mpd.dynamic,
            duration: mpd.duration.filter(|_| !mpd.dynamic),
            variants,
        });
    }
    let length = |m: &Media| (!m.live).then(|| m.segments.iter().map(|s| s.duration).sum());
    match hls::parse(&text, &url)? {
        Playlist::Media(media) => Ok(Probe {
            format: StreamFormat::Hls,
            live: media.live,
            duration: length(&media),
            variants: Vec::new(),
        }),
        Playlist::Master(master) => {
            let best = master.pick(None).ok_or_else(|| Error::Unsupported("no variants".into()))?;
            let text = fetch::get(&pool, &best.uri, None, MANIFEST_LIMIT).await?;
            let Playlist::Media(media) = hls::parse(&String::from_utf8_lossy(&text), &best.uri)? else {
                return Err(Error::Unsupported("a variant playlist lists more variants".into()));
            };
            let mut variants: Vec<ProbeVariant> = master
                .variants
                .iter()
                .map(|v| ProbeVariant { bandwidth: v.bandwidth, resolution: v.resolution })
                .collect();
            order(&mut variants);
            Ok(Probe { format: StreamFormat::Hls, live: media.live, duration: length(&media), variants })
        }
    }
}

/// One track's segments, and the container they make.
struct Track {
    media: Media,
    ext: &'static str,
    role: &'static str,
}

impl Run<'_> {
    async fn run(&self) -> Result<Outcome, Error> {
        let job = self.job;
        let ffmpeg = job.ffmpeg();
        if job.format == StreamFormat::Page {
            return Box::pin(self.page(ffmpeg.as_deref())).await;
        }
        let url = Url::parse(&job.url).map_err(|e| Error::Unsupported(format!("invalid URL: {e}")))?;
        let manifest = fetch::get(&self.pool, &url, None, MANIFEST_LIMIT).await?;
        let fetched = std::time::SystemTime::now();
        let text = String::from_utf8_lossy(&manifest);
        let stem = stem(job.name.as_deref(), &url);
        let tracks = if job.format == StreamFormat::Dash || looks_like_mpd(&text) {
            let mut mpd = dash::parse_at(&text, &url, fetched)?;
            if mpd.dynamic {
                // Which segments exist depends on the time; the server's clock says.
                let offset = dash::clock_offset(&mpd, &self.pool, fetched).await;
                if offset != 0.0 {
                    mpd = dash::parse_at(&text, &url, dash::shifted(fetched, offset))?;
                }
                let feed = live::Feed::dash(&url, &mpd, job.variant, offset)?;
                return Box::pin(live::record(self, feed, &stem, ffmpeg.as_deref())).await;
            }
            let mut tracks = Vec::new();
            if let Some(v) = mpd.pick_video(job.variant) {
                tracks.push(Track { media: dash::media(v, &self.pool).await?, ext: v.ext(), role: "video" });
            }
            if let Some(a) = mpd.pick_audio() {
                tracks.push(Track { media: dash::media(a, &self.pool).await?, ext: a.ext(), role: "audio" });
            }
            tracks
        } else {
            let (video_url, video, audio) = match hls::parse(&text, &url)? {
                Playlist::Media(media) => (url.clone(), media, None),
                Playlist::Master(master) => {
                    let variant =
                        master.pick(job.variant).ok_or_else(|| Error::Unsupported("no variants".into()))?;
                    let video = self.media_playlist(&variant.uri).await?;
                    let audio = match master.audio_for(variant) {
                        Some(rendition) => {
                            Some((rendition.uri.clone(), self.media_playlist(&rendition.uri).await?))
                        }
                        None => None,
                    };
                    (variant.uri.clone(), video, audio)
                }
            };
            if video.live {
                let mut feed = vec![(video_url, video)];
                feed.extend(audio);
                return Box::pin(live::record(self, live::Feed::Hls(feed), &stem, ffmpeg.as_deref())).await;
            }
            let audio = audio.map(|(_, media)| media);
            let ext = |m: &Media| if m.init.is_some() { "mp4" } else { "ts" };
            let mut tracks = vec![Track { ext: ext(&video), media: video, role: "video" }];
            if let Some(audio) = audio {
                tracks.push(Track { ext: ext(&audio), media: audio, role: "audio" });
            }
            tracks
        };
        if tracks.is_empty() {
            return Err(Error::Unsupported("nothing to download".into()));
        }
        Box::pin(self.save(tracks, &stem, ffmpeg.as_deref())).await
    }

    async fn media_playlist(&self, url: &Url) -> Result<Media, Error> {
        let text = fetch::get(&self.pool, url, None, MANIFEST_LIMIT).await?;
        match hls::parse(&String::from_utf8_lossy(&text), url)? {
            Playlist::Media(media) => Ok(media),
            Playlist::Master(_) => Err(Error::Unsupported("a variant playlist lists more variants".into())),
        }
    }

    /// Downloads the tracks (carrying on from an earlier run if there was one) and makes the
    /// final file: one track as it is, or remuxed to MP4; two muxed into one, or kept apart
    /// without ffmpeg.
    async fn save(&self, tracks: Vec<Track>, stem: &str, ffmpeg: Option<&Path>) -> Result<Outcome, Error> {
        let job = self.job;
        let single = tracks.len() == 1;
        let remux = single && tracks[0].ext == "ts" && job.wants_mp4() && ffmpeg.is_some();
        let merge = !single && ffmpeg.is_some();
        let mux_ext = if tracks.iter().any(|t| t.ext == "webm") { "mkv" } else { "mp4" };

        let (out, paths) = match self.resumable(&tracks) {
            Some(found) => found,
            None => self.reserve_files(&tracks, stem, (remux || merge).then_some(mux_ext))?,
        };
        let earlier = resume::load(&out).filter(|s| s.url == job.url).unwrap_or_else(|| Saved {
            url: job.url.clone(),
            tracks: paths
                .iter()
                .map(|p| TrackState { path: p.clone(), segments: 0, bytes: 0, init: 0, millis: 0 })
                .collect(),
        });
        let mut saver = Saver::new(&out, earlier);
        self.cleanup.add(saver.path().to_owned());
        for p in &paths {
            self.cleanup.add(part(p));
        }
        saver.save()?;
        let mut meter = Meter::new(self.progress, tracks.iter().map(|t| t.media.segments.len()).sum());
        meter.path(&out);
        let mut bytes = self.side_by_side(&tracks, saver, meter).await?;

        let mut note = None;
        let mut extra = Vec::new();
        if single && !remux {
            tokio::fs::rename(part(&out), &out).await?;
        } else if let (Some(ffmpeg), true) = (ffmpeg, remux || merge) {
            let made = if remux {
                ffmpeg::remux(ffmpeg, &part(&paths[0]), &part(&out)).await
            } else {
                let format = if mux_ext == "mkv" { "matroska" } else { "mp4" };
                ffmpeg::merge(ffmpeg, &part(&paths[0]), &part(&paths[1]), &part(&out), format).await
            };
            match made {
                Ok(()) => {
                    tokio::fs::rename(part(&out), &out).await?;
                    for p in &paths {
                        let _ = tokio::fs::remove_file(part(p)).await;
                    }
                    bytes = tokio::fs::metadata(&out).await.map_or(bytes, |m| m.len());
                }
                Err(e) if remux => {
                    // The .ts plays as it is.
                    let _ = tokio::fs::remove_file(part(&out)).await;
                    tokio::fs::rename(part(&paths[0]), &paths[0]).await?;
                    let _ = tokio::fs::remove_file(resume::sidecar(&out)).await;
                    let note = format!("Kept as .ts: converting to .mp4 failed ({e})");
                    return Ok(Outcome { path: paths[0].clone(), bytes, extra, note: Some(note) });
                }
                Err(e) => return Err(e),
            }
        } else {
            for p in &paths {
                tokio::fs::rename(part(p), p).await?;
            }
            extra = paths[1..].to_vec();
            note = Some("Video and audio are separate files: install ffmpeg to get one .mp4".to_owned());
        }
        if single && tracks[0].ext == "ts" && job.wants_mp4() && ffmpeg.is_none() {
            note = Some("Saved as .ts: install ffmpeg to get an .mp4".to_owned());
        }
        let _ = tokio::fs::remove_file(resume::sidecar(&out)).await;
        let path = if remux || merge || single { out } else { paths[0].clone() };
        Ok(Outcome { path, bytes, extra, note })
    }

    /// Downloads the tracks side by side, so a player gets sound with the picture; audio
    /// segments are small, so the audio gets fewer at once. The bytes in all.
    async fn side_by_side(&self, tracks: &[Track], saver: Saver, meter: Meter<'_>) -> Result<u64, Error> {
        let job = self.job;
        job.growing.begin(
            tracks
                .iter()
                .map(|t| growing::Plan {
                    role: t.role,
                    ext: t.ext,
                    init: t.media.init.is_some(),
                    durations: Some(t.media.segments.iter().map(|s| s.duration).collect()),
                    whole: whole(&t.media),
                })
                .collect(),
        );

        let (saver, meter) = (Mutex::new(saver), Mutex::new(meter));
        let (abort_tx, abort) = watch::channel(false);
        let audio_share = if tracks.len() == 1 { 0 } else { (job.parallel / 3).max(1) };
        let runs = tracks.iter().enumerate().map(|(i, t)| {
            let parallel = if i == 0 { job.parallel.saturating_sub(audio_share).max(1) } else { audio_share };
            let (saver, meter, abort, abort_tx) = (&saver, &meter, abort.clone(), &abort_tx);
            async move {
                let result = self.track(&t.media, i, parallel, saver, meter, abort).await;
                if matches!(&result, Err(e) if !matches!(e, Error::Stopped)) {
                    abort_tx.send_replace(true);
                }
                result
            }
        });
        let mut bytes = 0;
        let mut stopped = false;
        for result in futures_util::future::join_all(runs).await {
            match result {
                Ok(b) => bytes += b,
                Err(Error::Stopped) => stopped = true,
                Err(e) => return Err(e),
            }
        }
        if stopped {
            return Err(Error::Stopped);
        }
        Ok(bytes)
    }

    /// Fresh names: the output (`muxed` into one file of that type, if so) and each track's.
    fn reserve_files(
        &self,
        tracks: &[Track],
        stem: &str,
        muxed: Option<&str>,
    ) -> Result<(PathBuf, Vec<PathBuf>), Error> {
        let job = self.job;
        if let Some(previous) = &job.resume {
            resume::remove(previous);
            let _ = std::fs::remove_file(part(previous));
        }
        let single = tracks.len() == 1;
        if single && muxed.is_none() {
            let out = reserve(&job.dir, stem, tracks[0].ext, &self.cleanup)?;
            return Ok((out.clone(), vec![out]));
        }
        let out = muxed.map(|ext| reserve(&job.dir, stem, ext, &self.cleanup)).transpose()?;
        let paths = tracks
            .iter()
            .map(|t| {
                let name = if single { stem.to_owned() } else { format!("{stem}.{}", t.role) };
                reserve(&job.dir, &name, t.ext, &self.cleanup)
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok((out.unwrap_or_else(|| paths[0].clone()), paths))
    }

    /// An earlier run's files for these tracks, if there are any.
    fn resumable(&self, tracks: &[Track]) -> Option<(PathBuf, Vec<PathBuf>)> {
        let out = self.job.resume.clone()?;
        let saved = resume::load(&out)?;
        let fits = saved.url == self.job.url
            && saved.tracks.len() == tracks.len()
            && saved.tracks.iter().zip(tracks).all(|(s, t)| s.path.extension().is_some_and(|e| e == t.ext));
        fits.then(|| (out, saved.tracks.into_iter().map(|t| t.path).collect()))
    }

    /// Fetches a track's segments, `parallel` at once, and appends them in order to its part
    /// file, after any an earlier run saved. Ends early when `abort` is set.
    async fn track(
        &self,
        media: &Media,
        i: usize,
        parallel: usize,
        saver: &Mutex<Saver>,
        meter: &Mutex<Meter<'_>>,
        mut abort: watch::Receiver<bool>,
    ) -> Result<u64, Error> {
        let growing = &self.job.growing;
        let state =
            lock(saver).track(i).cloned().ok_or_else(|| Error::Unsupported("no such track".into()))?;
        let file_path = part(&state.path);
        let on_disk = tokio::fs::metadata(&file_path).await.map_or(0, |m| m.len());
        let (skip, mut written) =
            if state.bytes > 0 && on_disk >= state.bytes { (state.segments, state.bytes) } else { (0, 0) };
        let skip = usize::try_from(skip).unwrap_or(usize::MAX).min(media.segments.len());
        let keys = self.keys(&media.segments[skip..]).await?;
        let mut file = if written > 0 {
            let mut f = tokio::fs::OpenOptions::new().write(true).open(&file_path).await?;
            f.set_len(written).await?;
            f.seek(io::SeekFrom::End(0)).await?;
            lock(meter).resume(skip, written);
            growing.attach(i, &file_path);
            growing.resumed(i, skip, state.init, written);
            f
        } else {
            let f = tokio::fs::File::create(&file_path).await?;
            growing.attach(i, &file_path);
            f
        };
        if written == 0
            && let Some((uri, range)) = &media.init
        {
            let init = fetch::get(&self.pool, uri, *range, SEGMENT_LIMIT).await?;
            file.write_all(&init).await?;
            file.flush().await?;
            written += init.len() as u64;
            lock(saver).init(i, written);
            growing.init(i, written);
        }
        let mut done = u32::try_from(skip).unwrap_or(u32::MAX);
        // Media time of the segments complete, for playing what's saved while paused.
        let mut millis = to_millis(media.segments[..skip].iter().map(|s| s.duration).sum());
        let mut finish = self.finish.clone();
        if whole(media) && skip == 0 {
            // One file: written as it arrives, so a player can start on it.
            let segment = &media.segments[0];
            let fetched = tokio::select! {
                fetched = self.fetch_whole(&segment.uri, i, &mut file, written, meter) => fetched,
                _ = finish.wait_for(|&f| f) => Err(Error::Stopped),
                _ = abort.wait_for(|&a| a) => Err(Error::Stopped),
            };
            let ended = fetched.map(|len| {
                written += len;
                done = 1;
                millis += to_millis(segment.duration);
                lock(meter).finished();
                growing.segment(i, len, segment.duration);
            });
            file.sync_all().await?;
            lock(saver).record(i, done, written, millis)?;
            return ended.map(|()| written);
        }
        let mut segments = self.fetch_all(media.segments[skip..].to_vec(), keys, parallel);
        let ended = loop {
            let data = tokio::select! {
                data = segments.next() => data,
                _ = finish.wait_for(|&f| f) => break Err(Error::Stopped),
                _ = abort.wait_for(|&a| a) => break Err(Error::Stopped),
            };
            let data = match data {
                Some(Ok(data)) => data,
                Some(Err(e)) => break Err(e),
                None => break Ok(()),
            };
            file.write_all(&data).await?;
            file.flush().await?;
            let duration = media.segments.get(done as usize).map_or(0.0, |s| s.duration);
            written += data.len() as u64;
            done += 1;
            millis += to_millis(duration);
            lock(meter).segment(data.len() as u64);
            growing.segment(i, data.len() as u64, duration);
            if lock(saver).due() {
                file.sync_data().await?;
                lock(saver).record(i, done, written, millis)?;
            }
        };
        // Whatever ended it, what's written is kept for next time.
        file.sync_all().await?;
        lock(saver).record(i, done, written, millis)?;
        ended.map(|()| written)
    }

    /// Fetches a track that's one file into `file` (holding `start` bytes so far), as it
    /// arrives; the bytes it took.
    async fn fetch_whole(
        &self,
        url: &Url,
        i: usize,
        file: &mut tokio::fs::File,
        start: u64,
        meter: &Mutex<Meter<'_>>,
    ) -> Result<u64, Error> {
        let growing = &self.job.growing;
        let mut body = fetch::open(&self.pool, url, WHOLE_LIMIT).await?;
        growing.answered(i, body.length().map(|len| start + len));
        let mut got = 0;
        while let Some(chunk) = body.chunk().await.map_err(|e| Error::Http(url.to_string(), e))? {
            file.write_all(&chunk).await?;
            // A tokio file writes on a blocking thread after `write_all` returns: waiting for
            // that hands the bytes to the OS, so a player reading the file sees what `landed`
            // says is there.
            file.flush().await?;
            got += chunk.len() as u64;
            growing.landed(i, start + got);
            lock(meter).landed(chunk.len() as u64);
        }
        Ok(got)
    }

    /// The AES-128 keys these segments use.
    async fn keys(&self, segments: &[hls::Segment]) -> Result<Arc<HashMap<Url, Bytes>>, Error> {
        let mut keys: HashMap<Url, Bytes> = HashMap::new();
        for segment in segments {
            if let Key::Aes128 { uri, .. } = &segment.key
                && !keys.contains_key(uri)
            {
                keys.insert(uri.clone(), fetch::get(&self.pool, uri, None, KEY_LIMIT).await?);
            }
        }
        Ok(Arc::new(keys))
    }

    /// Segments' bytes, decrypted, in order; several are fetched at once.
    fn fetch_all(
        &self,
        segments: Vec<hls::Segment>,
        keys: Arc<HashMap<Url, Bytes>>,
        parallel: usize,
    ) -> impl futures_util::Stream<Item = Result<Bytes, Error>> + Send + use<> {
        // Owned futures only: borrowed ones trip up proving the whole download `Send`.
        let pool = self.pool.clone();
        let fetches = segments.into_iter().map(move |segment| {
            let (keys, pool) = (Arc::clone(&keys), pool.clone());
            async move {
                let data = fetch::get(&pool, &segment.uri, segment.range, SEGMENT_LIMIT).await?;
                match &segment.key {
                    Key::None => Ok(data),
                    Key::Aes128 { uri, iv } => {
                        let key = keys.get(uri).ok_or_else(|| Error::Unsupported("missing key".into()))?;
                        crypto::decrypt(key, crypto::iv_for(*iv, segment.sequence), &data).map(Bytes::from)
                    }
                }
            }
        });
        stream::iter(fetches).buffered(parallel.max(1))
    }

    /// A page through yt-dlp: formats Haul can fetch itself go through the engine or the
    /// stream code; the rest through yt-dlp.
    async fn page(&self, ffmpeg: Option<&Path>) -> Result<Outcome, Error> {
        let job = self.job;
        let ytdlp = match &job.ytdlp {
            Some(path) => Some(path.clone()).filter(|p| p.is_file()),
            None => ytdlp::find(),
        }
        .ok_or(Error::NoYtdlp)?;
        let info = ytdlp::resolve(&ytdlp, &job.url, &job.headers).await?;
        if info.playlist.is_some() {
            // yt-dlp would fetch every video of it; whole playlists go through the picker, and
            // only where the site allows.
            return Err(Error::Unsupported(
                "this link is a playlist or channel, not one video; add it from the New download dialog"
                    .into(),
            ));
        }
        let wanted = job.format_id.clone().or_else(|| info.best.clone());
        let native = wanted.as_deref().and_then(|id| info.format(id)).and_then(ytdlp::Format::native);
        let stem = match job.name.as_deref() {
            Some(name) => clean(&file_stem(name)),
            None => clean(info.title.as_deref().unwrap_or("video")),
        };
        match native {
            Some(n) if n.kind == ytdlp::NativeKind::Hls => {
                let http = format_http(job, &n.url, &n.headers)?;
                let sub = Job {
                    url: n.url,
                    format: StreamFormat::Hls,
                    http,
                    // Native HLS uses the origin-scoped HTTP configuration.
                    headers: Vec::new(),
                    name: Some(format!("{stem}.mp4")),
                    ..job.clone()
                };
                let run = Run {
                    job: &sub,
                    progress: self.progress,
                    cleanup: Cleanup::default(),
                    pool: HttpPool::new(sub.http.clone()),
                    recording: AtomicBool::new(false),
                    finish: self.finish.clone(),
                };
                let result = Box::pin(run.run()).await;
                self.cleanup.adopt(&run.cleanup);
                result
            }
            Some(n) => {
                let http = format_http(job, &n.url, &n.headers)?;
                let ext =
                    info.format(wanted.as_deref().unwrap_or_default()).map_or("mp4", |f| f.ext.as_str());
                let out = match &job.resume {
                    Some(prev) if prev.extension().is_some_and(|e| e == ext) && part(prev).exists() => {
                        prev.clone()
                    }
                    _ => job.dir.join(format!("{stem}.{}", clean(ext))),
                };
                Box::pin(self.file(&n.url, http, &out)).await
            }
            None => {
                let mut meter = Meter::new(self.progress, 0);
                let path = ytdlp::fetch(
                    &ytdlp,
                    &job.url,
                    wanted.as_deref(),
                    &job.headers,
                    &job.dir,
                    &stem,
                    ffmpeg,
                    |done, total| meter.bytes_of(done, total),
                )
                .await?;
                let bytes = tokio::fs::metadata(&path).await.map_or(0, |m| m.len());
                Ok(Outcome { path, bytes, extra: Vec::new(), note: None })
            }
        }
    }

    /// One plain file through the engine, resumable through its own part file.
    async fn file(&self, url: &str, http: HttpConfig, out: &Path) -> Result<Outcome, Error> {
        let source = haul_http::HttpSource::new(url, http).map_err(|e| Error::Http(url.to_owned(), e))?;
        let (tx, mut rx) = watch::channel(haul_engine::Progress::default());
        let mut meter = Meter::new(self.progress, 0);
        tokio::fs::create_dir_all(&self.job.dir).await?;
        let mut download =
            haul_engine::Download::new(Arc::new(source), haul_engine::Target::Preferred(out.to_owned()));
        if let Some((journal, key)) = &self.job.file_journal {
            download = download.journal(Arc::clone(journal), key.clone());
        }
        let mut finish = self.finish.clone();
        let run = download
            .progress(tx)
            .stop_when(async move {
                let _ = finish.wait_for(|&f| f).await;
            })
            .run();
        tokio::pin!(run);
        let outcome = loop {
            tokio::select! {
                result = &mut run => break result,
                Ok(()) = rx.changed() => {
                    let p = rx.borrow_and_update().clone();
                    if let Some(path) = p.path.as_deref()
                        && meter.state.path.as_deref() != Some(path)
                    {
                        meter.path(path);
                    }
                    meter.bytes_of(p.done, p.size);
                }
            }
        };
        let outcome = outcome.map_err(|e| match e {
            haul_engine::Error::Source(e) => Error::Http(url.to_owned(), e),
            haul_engine::Error::Disk(e) => Error::Io(e),
            haul_engine::Error::Stopped => Error::Stopped,
            other => Error::Unsupported(other.to_string()),
        })?;
        Ok(Outcome {
            path: outcome.path.unwrap_or_else(|| out.to_owned()),
            bytes: outcome.bytes + outcome.resumed,
            extra: Vec::new(),
            note: None,
        })
    }
}

/// The job's headers, plus those yt-dlp says the format needs (which win).
fn format_http(job: &Job, url: &str, extra: &[(String, String)]) -> Result<HttpConfig, Error> {
    let mut cfg = job.http.clone();
    if !haul_types::same_http_origin(&job.url, url) {
        cfg.headers.clear();
        cfg.credentials = None;
    }
    for (name, value) in extra {
        let bad = |e: &dyn std::fmt::Display| Error::Unsupported(format!("bad header from yt-dlp: {e}"));
        let name = http::HeaderName::try_from(name.as_str()).map_err(|e| bad(&e))?;
        let value = http::HeaderValue::try_from(value.as_str()).map_err(|e| bad(&e))?;
        if name == http::header::USER_AGENT {
            value.to_str().unwrap_or_default().clone_into(&mut cfg.user_agent);
        } else {
            cfg.headers.insert(name, value);
        }
    }
    Ok(cfg)
}

#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "media time")]
fn to_millis(secs: f64) -> u64 {
    (secs * 1000.0).round().max(0.0) as u64
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn looks_like_mpd(text: &str) -> bool {
    let head: String = text.chars().take(2048).collect();
    head.contains("<MPD")
}

fn part(path: &Path) -> PathBuf {
    haul_engine::part_path(path)
}

/// The file stem: the preferred name, else the URL's (playlist names like `index` are useless).
fn stem(name: Option<&str>, url: &Url) -> String {
    let from_name = name.map(file_stem);
    let from_url = url
        .path_segments()
        .and_then(|mut s| s.next_back())
        .map(|last| Path::new(last).file_stem().map_or(String::new(), |s| s.to_string_lossy().into_owned()))
        .filter(|s| {
            !matches!(
                s.to_ascii_lowercase().as_str(),
                "" | "index" | "master" | "playlist" | "manifest" | "chunklist" | "main" | "video"
            )
        });
    clean(&from_name.or(from_url).unwrap_or_else(|| "video".to_owned()))
}

fn file_stem(name: &str) -> String {
    Path::new(name).file_stem().map_or(name.to_owned(), |s| s.to_string_lossy().into_owned())
}

/// Safe as a file name on every OS.
fn clean(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let clean = clean.trim().trim_matches('.').chars().take(180).collect::<String>();
    if clean.is_empty() { "video".to_owned() } else { clean }
}

/// A free `<stem>.<ext>` (or `<stem> (n).<ext>`) in `dir`, reserved by creating its part file.
fn reserve(dir: &Path, stem: &str, ext: &str, cleanup: &Cleanup) -> Result<PathBuf, Error> {
    std::fs::create_dir_all(dir)?;
    for n in 0..10_000 {
        let name = if n == 0 { format!("{stem}.{ext}") } else { format!("{stem} ({n}).{ext}") };
        let path = dir.join(name);
        if path.exists() {
            continue;
        }
        match std::fs::OpenOptions::new().write(true).create_new(true).open(part(&path)) {
            Ok(_) => {
                cleanup.add(part(&path));
                return Ok(path);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    Err(Error::Io(io::Error::new(io::ErrorKind::AlreadyExists, "no free file name")))
}

/// Part files to delete if the download fails for good.
#[derive(Debug, Default)]
struct Cleanup(Mutex<Vec<PathBuf>>);

impl Cleanup {
    fn add(&self, path: PathBuf) {
        let mut list = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if !list.contains(&path) {
            list.push(path);
        }
    }

    fn adopt(&self, other: &Self) {
        for path in other.0.lock().unwrap_or_else(PoisonError::into_inner).drain(..) {
            self.add(path);
        }
    }

    /// Keeps everything, to resume from.
    fn forget(&self) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).clear();
    }

    fn remove_all(&self) {
        for path in self.0.lock().unwrap_or_else(PoisonError::into_inner).drain(..) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// One unencrypted file fetched whole, with no initialisation section: written as it arrives.
fn whole(media: &Media) -> bool {
    matches!(media.segments.as_slice(), [only] if only.range.is_none() && only.key == Key::None)
        && media.init.is_none()
}

/// How often bytes still arriving are published: a body comes in many small chunks.
const SHOW_EVERY: Duration = Duration::from_millis(100);

/// Turns segment completions into [`Progress`] with a rate over the last couple of seconds.
struct Meter<'a> {
    tx: &'a watch::Sender<Progress>,
    state: Progress,
    window: std::collections::VecDeque<(Instant, u64)>,
    started: Instant,
    /// When bytes were last published.
    shown: Instant,
    /// Bytes from an earlier run, left out of the rate.
    resumed: u64,
}

impl<'a> Meter<'a> {
    fn new(tx: &'a watch::Sender<Progress>, segments: usize) -> Self {
        let state = Progress { segments: u32::try_from(segments).unwrap_or(u32::MAX), ..Progress::default() };
        tx.send_replace(state.clone());
        let now = Instant::now();
        Self { tx, state, window: std::collections::VecDeque::new(), started: now, shown: now, resumed: 0 }
    }

    fn path(&mut self, path: &Path) {
        self.state.path = Some(path.to_owned());
        self.tx.send_replace(self.state.clone());
    }

    /// Segments and bytes an earlier run already saved.
    fn resume(&mut self, segments: usize, bytes: u64) {
        self.state.segments_done += u32::try_from(segments).unwrap_or(u32::MAX);
        self.state.done += bytes;
        self.resumed += bytes;
        self.window.clear();
        self.estimate();
        self.tx.send_replace(self.state.clone());
    }

    /// More segments to fetch (a live playlist grew).
    fn more(&mut self, segments: usize) {
        self.state.segments += u32::try_from(segments).unwrap_or(u32::MAX);
    }

    fn segment(&mut self, len: u64) {
        self.state.segments_done += 1;
        self.state.done += len;
        self.estimate();
        self.bytes(self.state.done);
    }

    /// Bytes of a segment still arriving; published every [`SHOW_EVERY`] at most (finishing
    /// the segment publishes the rest).
    fn landed(&mut self, len: u64) {
        self.state.done += len;
        if self.shown.elapsed() >= SHOW_EVERY {
            self.bytes(self.state.done);
        }
    }

    /// A segment whose bytes were counted as they landed is finished.
    fn finished(&mut self) {
        self.state.segments_done += 1;
        self.estimate();
        self.tx.send_replace(self.state.clone());
    }

    fn estimate(&mut self) {
        let (n, total) = (u64::from(self.state.segments_done), u64::from(self.state.segments));
        if n > 0 {
            self.state.estimate =
                Some(if n >= total { self.state.done } else { self.state.done / n * total });
        }
    }

    fn bytes_of(&mut self, done: u64, total: Option<u64>) {
        self.state.estimate = total;
        self.bytes(done);
    }

    fn bytes(&mut self, done: u64) {
        let now = Instant::now();
        self.state.done = done;
        let counted = done.saturating_sub(self.resumed);
        self.window.push_back((now, counted));
        while self.window.front().is_some_and(|(t, _)| now.duration_since(*t) > Duration::from_secs(3)) {
            self.window.pop_front();
        }
        let (t0, d0) = self.window.front().copied().unwrap_or((self.started, 0));
        let secs = now.duration_since(t0).as_secs_f64();
        #[expect(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a rate"
        )]
        let rate = if secs > 0.2 { (counted.saturating_sub(d0) as f64 / secs) as u64 } else { 0 };
        self.state.rate = Rate(rate);
        self.shown = now;
        self.tx.send_replace(self.state.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_arriving_are_published_now_and_then() {
        let (tx, mut rx) = watch::channel(Progress::default());
        let mut meter = Meter::new(&tx, 1);
        rx.mark_unchanged();
        for _ in 0..10_000 {
            meter.landed(10);
        }
        // Not once per chunk: within a tenth of a second, none of them.
        assert!(!rx.has_changed().unwrap() || rx.borrow_and_update().done < 100_000);
        meter.finished();
        assert_eq!(rx.borrow_and_update().done, 100_000, "finishing shows them all");
    }
}
