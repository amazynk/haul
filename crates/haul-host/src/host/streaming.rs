//! Playing tasks while they download (a local stream URL per task), and asking yt-dlp what a
//! video page offers (or haul-media what an HLS/DASH manifest does).
//!
//! A paused video task plays what it has saved: its progress file and part files are read
//! again ([`Growing::saved`]) without resuming the download, so it works with the link
//! expired, offline and without taking a download slot. Only when nothing playable was saved
//! (or an older version saved it without its length) does Play carry the download on instead.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Arc,
};

use haul_engine::Playhead;
use haul_ipc::{Kind, LiveRecording, PageFormat, PageInfo, PageMedia, State, TaskView, Totals};
use haul_media::{
    Growing, GrowingStream,
    serve::{DiskFile, PartialFile, Playable, SeekableFile, StreamServer, is_media},
};
use haul_store::TaskStatus;
use haul_types::TaskId;

use super::Host;
use crate::runner::Event;

/// Pages remembered for clients.
const PAGES_KEPT: usize = 8;

#[derive(Debug, Default)]
pub(crate) struct Streaming {
    server: Option<StreamServer>,
    /// Per HTTP task: what the download has written and where a player reads.
    playheads: HashMap<TaskId, Playhead>,
    /// Per video task: the segments it has downloaded so far.
    growing: HashMap<TaskId, Growing>,
    urls: HashMap<TaskId, String>,
    /// Tasks whose URL serves what they saved while paused, not their running download.
    saved_views: HashSet<TaskId>,
    /// Live recordings so far.
    recording: HashMap<TaskId, LiveRecording>,
    pages: Vec<PageMedia>,
}

impl Streaming {
    pub(crate) fn playhead(&mut self, id: TaskId) -> Playhead {
        self.playheads.entry(id).or_default().clone()
    }

    pub(crate) fn growing(&mut self, id: TaskId) -> Growing {
        self.growing.entry(id).or_default().clone()
    }

    /// Adds stream URLs and page answers to what clients see.
    pub(crate) fn annotate(&self, mut tasks: Vec<TaskView>, mut totals: Totals) -> (Vec<TaskView>, Totals) {
        for t in &mut tasks {
            t.stream_url = self.urls.get(&t.id).cloned();
            let active = matches!(t.state, State::Probing | State::Running | State::Throttled(_));
            t.recording = self.recording.get(&t.id).copied().filter(|_| active);
        }
        totals.pages.clone_from(&self.pages);
        (tasks, totals)
    }

    pub(crate) fn forget(&mut self, id: TaskId) {
        self.playheads.remove(&id);
        self.growing.remove(&id);
        self.recording.remove(&id);
        self.stop(id);
    }

    /// A video task starts (again); it shows as recording once it says so.
    pub(crate) fn not_recording(&mut self, id: TaskId) {
        self.recording.remove(&id);
    }

    pub(crate) fn stop(&mut self, id: TaskId) {
        self.saved_views.remove(&id);
        if let (Some(url), Some(server)) = (self.urls.remove(&id), &self.server) {
            server.remove(&url);
        }
        if let Some(growing) = self.growing.get(&id) {
            growing.release();
        }
    }

    pub(crate) fn resolved(&mut self, url: &str, result: Result<PageInfo, haul_ipc::Msg>) {
        if let Some(page) = self.pages.iter_mut().find(|p| p.url == url) {
            page.result = Some(result);
        }
    }
}

impl Host {
    /// A live recording has `secs` seconds of video.
    pub(super) fn recorded(&mut self, id: TaskId, secs: u64) {
        let Some(task) = self.tasks.iter().find(|t| t.record.id == id) else { return };
        let limit = task.record.media.as_ref().and_then(|m| m.record_secs);
        self.streaming.recording.insert(id, LiveRecording { secs, limit });
    }

    /// Serves the task's file for players; the URL shows in its view.
    pub(super) fn stream(&mut self, id: TaskId) -> Option<String> {
        let i = self.tasks.iter().position(|t| t.record.id == id && t.listed())?;
        let task = &self.tasks[i];
        let paused_video = task.kind == Kind::Video && task.record.status == TaskStatus::Paused;
        if let Some(url) = self.streaming.urls.get(&id) {
            // What a paused video saved doesn't follow its download once that carries on.
            if !self.streaming.saved_views.contains(&id) || paused_video {
                return Some(url.clone());
            }
            self.streaming.stop(id);
        }
        let Some((file, ext)) = self.playable(i) else {
            if paused_video {
                // Nothing saved to play yet: carrying on is the way to get something.
                tracing::info!(%id, "a paused video has nothing saved to play; resuming it");
                self.resume_for_play(i);
            }
            return None;
        };
        if self.streaming.server.is_none() {
            match StreamServer::start() {
                Ok(server) => self.streaming.server = Some(server),
                Err(e) => {
                    tracing::warn!(error = %e, "could not start the stream server");
                    return None;
                }
            }
        }
        // Playing a paused download carries it on; a paused video plays what it saved instead.
        if !paused_video {
            self.resume_for_play(i);
        }
        let task = &self.tasks[i];
        let mut name = task.view(std::time::Instant::now()).display_name().to_owned();
        if let Some(ext) = ext {
            // Served as a playlist of the segments so far, or as its files as they land.
            let stem = Path::new(&name).file_stem().map(|s| s.to_string_lossy().into_owned());
            name = format!("{}.{ext}", stem.unwrap_or(name));
        }
        let url = self.streaming.server.as_ref()?.add(&name, file);
        self.streaming.urls.insert(id, url.clone());
        Some(url)
    }

    fn resume_for_play(&mut self, i: usize) {
        let task = &mut self.tasks[i];
        if task.record.status == TaskStatus::Paused {
            task.record.status = TaskStatus::Queued;
            let record = task.record.clone();
            self.save(&record);
        }
    }

    pub(super) fn play(&mut self, id: TaskId, player: Option<&Path>) {
        let Some(url) = self.stream(id) else { return };
        if let Err(e) = haul_media::player::open(&url, player) {
            tracing::warn!(error = %e, "could not open a player");
        }
    }

    /// What a player is given for task `i`, and for unfinished video the extension its link
    /// needs (`m3u8`, `mpd`, or the file's own).
    fn playable(&mut self, i: usize) -> Option<(Arc<dyn Playable>, Option<&'static str>)> {
        let task = &self.tasks[i];
        let id = task.record.id;
        if task.record.status == TaskStatus::Done && task.kind != Kind::Torrent {
            return task.record.path.clone().map(|p| (Arc::new(DiskFile::new(p)) as Arc<dyn Playable>, None));
        }
        match task.kind {
            Kind::Http => {
                let name = task.view(std::time::Instant::now()).display_name().to_owned();
                Some((Arc::new(PartialFile::new(self.streaming.playhead(id), &name)), None))
            }
            Kind::Torrent => {
                let torrents = self.torrents.clone()?;
                let status = task.torrent.as_deref()?;
                // The biggest audio or video file, else the biggest.
                let (index, file) = status
                    .files
                    .iter()
                    .enumerate()
                    .max_by_key(|(_, f)| (is_media(&f.path.to_string_lossy()), f.size))?;
                let link = task.record.url.clone();
                let name = file.path.to_string_lossy().into_owned();
                let open = move || {
                    let (torrents, link) = (torrents.clone(), link.clone());
                    async move {
                        let torrent =
                            torrents.get(&link).await.ok_or_else(|| std::io::Error::other("torrent gone"))?;
                        torrent.stream(index).await.map_err(|e| std::io::Error::other(format!("{e:#}")))
                    }
                };
                Some((Arc::new(SeekableFile::new(file.size, &name, open)), None))
            }
            // Segmented video plays as HLS of the segments downloaded so far, or (WebM, a file
            // fetched whole) as its files as they land.
            Kind::Video => {
                // Paused: what it saved, read from disk (just as long as what's there).
                let saved = (task.record.status == TaskStatus::Paused)
                    .then(|| task.record.path.as_deref().and_then(Growing::saved))
                    .flatten();
                if let Some(saved) = saved {
                    self.streaming.saved_views.insert(id);
                    let ext = saved.view_ext();
                    return Some((Arc::new(GrowingStream::new(saved)), Some(ext)));
                }
                let growing = self.streaming.growing.get(&id).filter(|g| g.playable())?.clone();
                let ext = growing.view_ext();
                Some((Arc::new(GrowingStream::new(growing)), Some(ext)))
            }
        }
    }

    /// Asks yt-dlp about a page in the background.
    /// With `pick`, clients open their playlist picker for it.
    pub(super) fn resolve_media(&mut self, url: String, headers: Vec<(String, String)>, pick: bool) {
        let pages = &mut self.streaming.pages;
        pages.retain(|p| p.url != url);
        if pages.len() >= PAGES_KEPT {
            pages.remove(0);
        }
        pages.push(PageMedia { url: url.clone(), result: None, pick });
        let events = self.events.clone();
        // An HLS or DASH link is looked at directly: no yt-dlp needed.
        if is_manifest(&url) {
            let http = crate::runner::http_config(self.http_config(), &headers);
            tokio::spawn(async move {
                let result = match http {
                    Err(e) => Err(haul_ipc::Msg::text(e.to_string())),
                    Ok(http) => haul_media::probe(&url, http)
                        .await
                        .map(probe_info)
                        .map_err(|e| haul_ipc::Msg::text(e.to_string())),
                };
                let _ = events.send(Event::Resolved(url, result));
            });
            return;
        }
        let ytdlp = self.ytdlp_for_use();
        let lister = self.lister();
        tokio::spawn(async move {
            let result = match ytdlp {
                None => Err(haul_ipc::Msg::new("ytdlp-missing")),
                Some(ytdlp) => super::playlist::resolve_page(&ytdlp, &url, &headers, lister).await,
            };
            let _ = events.send(Event::Resolved(url, result));
        });
    }
}

/// An `.m3u8` or `.mpd` link.
fn is_manifest(url: &str) -> bool {
    let path = Path::new(url.split(['?', '#']).next().unwrap_or(url));
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("m3u8") || e.eq_ignore_ascii_case("mpd"))
}

/// What a manifest offers, as a page's formats: one per video variant, keyed by bandwidth.
#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "display values")]
fn probe_info(probe: haul_media::Probe) -> PageInfo {
    PageInfo {
        title: None,
        duration: probe.duration.map(|d| d.round() as u64),
        best: Some(String::new()),
        playlist: None,
        live: probe.live,
        stream: Some(probe.format),
        formats: probe
            .variants
            .into_iter()
            .map(|v| PageFormat {
                id: v.bandwidth.to_string(),
                ext: "mp4".to_owned(),
                note: v.resolution.map(|(_, h)| format!("{h}p")),
                width: v.resolution.map(|(w, _)| w),
                height: v.resolution.map(|(_, h)| h),
                bitrate: Some(v.bandwidth / 1000),
                size: None,
                video: true,
                audio: true,
            })
            .collect(),
    }
}

#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "display values")]
pub(super) fn page_info(info: haul_media::ytdlp::Info) -> PageInfo {
    PageInfo {
        live: info.live,
        stream: None,
        playlist: None,
        title: info.title,
        duration: info.duration.map(|d| d.round() as u64),
        best: info.best,
        formats: info
            .formats
            .into_iter()
            .map(|f| PageFormat {
                id: f.id,
                ext: f.ext,
                note: f.note,
                width: f.width,
                height: f.height,
                bitrate: f.bitrate.map(|b| b.round() as u64),
                size: f.size,
                video: f.video,
                audio: f.audio,
            })
            .collect(),
    }
}
