//! Playing segmented video (HLS, DASH, live recordings) while it downloads. The download says
//! where each track's segments land in its part file, and [`GrowingStream`] serves them to
//! players as a local HLS playlist: a master playlist, one media playlist per track, and each
//! segment as its own resource. An on-demand video lists every segment from the start (a read
//! of one not downloaded yet waits for it), so players see its whole length and start at the
//! beginning; a live recording lists the segments recorded so far and grows.
//!
//! What HLS can't carry (`WebM`, or an MP4 without an initialisation section, such as a DASH
//! video that's one file fetched whole) is served as the track's file itself, read as its bytes
//! land: one track as that file, several through a local DASH manifest naming each track's.
//!
//! The part files are read through handles opened when they're created, so the bytes stay
//! readable after the download renames or merges them away.

use std::{
    fmt::Write as _,
    io,
    path::Path,
    sync::{Arc, Mutex, PoisonError},
};

use bytes::Bytes;
use futures_util::{StreamExt, future::BoxFuture, stream::BoxStream};
use tokio::sync::watch;

use crate::serve::{CHUNK, Playable, content_type};

const PLAYLIST: &str = "application/vnd.apple.mpegurl";

/// What a segmented download has written so far. Cheap to clone: clones share it.
#[derive(Clone, Default)]
pub struct Growing {
    tx: Arc<watch::Sender<State>>,
}

impl std::fmt::Debug for Growing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = self.tx.borrow();
        f.debug_struct("Growing").field("tracks", &s.tracks.len()).field("ended", &s.ended).finish()
    }
}

#[derive(Default)]
struct State {
    tracks: Vec<Track>,
    /// The download stopped (finished or not): nothing more will be written.
    ended: bool,
    /// A player was given this, so the part files' handles are kept after the download ends.
    viewed: bool,
}

struct Track {
    role: &'static str,
    ext: &'static str,
    /// Plays as an HLS track: MPEG-TS, or fragmented MP4 with an initialisation section.
    streamable: bool,
    /// One resource fetched whole whose response hasn't come yet: its length (`expected`)
    /// may come with it.
    unanswered: bool,
    /// What the file will hold in all, once known.
    expected: Option<u64>,
    /// Bytes in the file so far, finished segments or not.
    landed: u64,
    file: Option<Arc<std::fs::File>>,
    /// Length of the initialisation section at the start of the file, once written.
    init: Option<u64>,
    entries: Vec<Entry>,
    /// On demand: `entries` lists every segment from the start (else only finished ones).
    planned: bool,
    /// Entries finished, from the first.
    done: usize,
    written: u64,
}

struct Entry {
    duration: f64,
    /// Offset and length in the file, once written.
    at: Option<(u64, u64)>,
}

/// A track about to download.
#[derive(Debug, Clone)]
pub(crate) struct Plan {
    pub(crate) role: &'static str,
    pub(crate) ext: &'static str,
    pub(crate) init: bool,
    /// Every segment's duration, on demand; `None` while recording live.
    pub(crate) durations: Option<Vec<f64>>,
    /// One resource fetched whole (and written as it arrives).
    pub(crate) whole: bool,
}

/// How a [`GrowingStream`] is served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    /// A local HLS playlist of the segments.
    Hls,
    /// A local DASH manifest naming each track's file.
    Dash,
    /// The one track's file.
    File,
}

impl Growing {
    pub fn new() -> Self {
        Self::default()
    }

    /// What an unfinished, stopped download saved beside `out` (its [`crate::Progress::path`]),
    /// read from its progress file and part files without downloading anything: each track's
    /// complete segments play as one. `None` when nothing playable was saved, or the run that
    /// saved it didn't record how long it is.
    pub fn saved(out: &Path) -> Option<Self> {
        let saved = crate::resume::load(out)?;
        let mut tracks = Vec::new();
        for (i, t) in saved.tracks.iter().enumerate() {
            let file = std::fs::File::open(crate::part(&t.path)).ok()?;
            if t.millis == 0 || t.bytes <= t.init || file.metadata().ok()?.len() < t.bytes {
                return None;
            }
            let ext = match t.path.extension()?.to_str()? {
                "ts" => "ts",
                "mp4" => "mp4",
                "webm" => "webm",
                _ => return None,
            };
            let audio = t.path.file_stem().is_some_and(|s| s.to_string_lossy().ends_with(".audio"));
            #[expect(clippy::cast_precision_loss, reason = "media time")]
            let duration = t.millis as f64 / 1000.0;
            tracks.push(Track {
                role: if audio || i > 0 { "audio" } else { "video" },
                ext,
                streamable: ext == "ts" || (ext == "mp4" && t.init > 0),
                unanswered: false,
                expected: Some(t.bytes),
                landed: t.bytes,
                file: Some(Arc::new(file)),
                init: (ext == "mp4").then_some(t.init),
                entries: vec![Entry { duration, at: Some((t.init, t.bytes - t.init)) }],
                planned: false,
                done: 1,
                written: t.bytes,
            });
        }
        let growing = Self::new();
        growing.tx.send_modify(|s| {
            s.tracks = tracks;
            s.ended = true;
        });
        growing.playable().then_some(growing)
    }

    /// There's something a player can start on now.
    pub fn playable(&self) -> bool {
        let s = self.tx.borrow();
        !s.tracks.is_empty() && s.tracks.iter().all(|t| t.file.is_some() || !s.ended)
    }

    /// How it's served to players: HLS when every track can be, else the files as they land.
    pub fn view(&self) -> View {
        view_of(&self.tx.borrow())
    }

    /// The extension a player's link to it should have: `m3u8`, `mpd`, or the file's own.
    pub fn view_ext(&self) -> &'static str {
        let s = self.tx.borrow();
        match view_of(&s) {
            View::Hls => "m3u8",
            View::Dash => "mpd",
            View::File => s.tracks.first().map_or("mp4", |t| t.ext),
        }
    }

    /// A download starts (again): what was published before is replaced.
    pub(crate) fn begin(&self, plans: Vec<Plan>) {
        self.tx.send_modify(|s| {
            s.ended = false;
            s.tracks = plans
                .into_iter()
                .map(|p| Track {
                    role: p.role,
                    ext: p.ext,
                    streamable: p.ext == "ts" || (p.ext == "mp4" && p.init),
                    unanswered: p.whole,
                    expected: None,
                    landed: 0,
                    file: None,
                    init: None,
                    planned: p.durations.is_some(),
                    entries: p
                        .durations
                        .unwrap_or_default()
                        .into_iter()
                        .map(|duration| Entry { duration, at: None })
                        .collect(),
                    done: 0,
                    written: 0,
                })
                .collect();
        });
    }

    /// Track `i` writes to `path`; it's opened for reading now.
    pub(crate) fn attach(&self, i: usize, path: &Path) {
        match std::fs::File::open(path) {
            Ok(file) => self.with(i, |t| t.file = Some(Arc::new(file))),
            Err(e) => tracing::debug!(error = %e, "can't read a part file to play it"),
        }
    }

    pub(crate) fn init(&self, i: usize, len: u64) {
        self.with(i, |t| {
            t.init = Some(len);
            t.written = len;
            t.landed = len;
        });
    }

    /// Track `i`'s whole resource answered: its file will hold `len` bytes in all, when the
    /// response said.
    pub(crate) fn answered(&self, i: usize, len: Option<u64>) {
        self.with(i, |t| {
            t.unanswered = false;
            t.expected = len;
        });
    }

    /// Track `i`'s file holds `len` bytes now, though its segment isn't finished.
    pub(crate) fn landed(&self, i: usize, len: u64) {
        self.with(i, |t| t.landed = t.landed.max(len));
    }

    /// An earlier run wrote `segments` segments, `bytes` in all with an initialisation section
    /// of `init` bytes; they're played as one long segment.
    pub(crate) fn resumed(&self, i: usize, segments: usize, init: u64, bytes: u64) {
        self.with(i, |t| {
            if t.ext == "mp4" {
                if init == 0 {
                    t.streamable = false;
                }
                t.init = Some(init);
            }
            let start = t.init.unwrap_or(0);
            let n = segments.min(t.entries.len());
            let duration = t.entries.drain(..n).map(|e| e.duration).sum();
            if bytes > start {
                t.entries.insert(0, Entry { duration, at: Some((start, bytes - start)) });
                t.done = 1;
            }
            t.written = bytes;
            t.landed = bytes;
        });
    }

    /// Track `i` finished its next segment: `len` bytes playing for `duration` seconds.
    pub(crate) fn segment(&self, i: usize, len: u64, duration: f64) {
        self.with(i, |t| {
            let at = Some((t.written, len));
            match t.entries.get_mut(t.done).filter(|_| t.planned) {
                Some(entry) => entry.at = at,
                None => t.entries.push(Entry { duration, at }),
            }
            t.done += 1;
            t.written += len;
            t.landed = t.landed.max(t.written);
        });
    }

    /// Nothing more will be written. Unless a player has it, the part files are let go of.
    pub(crate) fn end(&self) {
        self.tx.send_modify(|s| {
            s.ended = true;
            if !s.viewed {
                for t in &mut s.tracks {
                    t.file = None;
                }
            }
        });
    }

    /// No player has it any more: once the download has ended, the part files are let go of.
    pub fn release(&self) {
        self.tx.send_modify(|s| s.viewed = false);
        if self.tx.borrow().ended {
            self.end();
        }
    }

    fn with(&self, i: usize, f: impl FnOnce(&mut Track)) {
        self.tx.send_modify(|s| {
            if let Some(t) = s.tracks.get_mut(i) {
                f(t);
            }
        });
    }
}

/// Serves a [`Growing`] download as HLS. Its own URL is the master playlist.
pub struct GrowingStream {
    growing: Growing,
}

impl std::fmt::Debug for GrowingStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GrowingStream").field("growing", &self.growing).finish()
    }
}

impl GrowingStream {
    pub fn new(growing: Growing) -> Self {
        growing.tx.send_modify(|s| s.viewed = true);
        Self { growing }
    }

    /// The one track's file, when that's what's served.
    fn file(&self) -> Option<Landing> {
        (self.growing.view() == View::File).then(|| Landing::new(self.growing.clone(), 0))
    }

    /// The manifest: HLS, or DASH naming each track's file.
    fn manifest(&self) -> Bytes {
        if self.growing.view() == View::Dash { self.dash() } else { self.master() }
    }

    /// A static DASH manifest with each track's whole file as its one representation.
    fn dash(&self) -> Bytes {
        let s = self.growing.tx.borrow();
        let length = s
            .tracks
            .iter()
            .filter(|t| t.planned)
            .map(|t| t.entries.iter().map(|e| e.duration).sum::<f64>())
            .fold(0.0, f64::max);
        let mut text = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<MPD xmlns=\"urn:mpeg:dash:schema:mpd:2011\" \
             type=\"static\" profiles=\"urn:mpeg:dash:profile:isoff-on-demand:2011\" minBufferTime=\"PT2S\"",
        );
        if length > 0.0 {
            let _ = write!(text, " mediaPresentationDuration=\"PT{length:.3}S\"");
        }
        text.push_str(">\n<Period>\n");
        for (i, t) in s.tracks.iter().enumerate() {
            let kind = if t.role == "audio" { "audio" } else { "video" };
            let sub = match t.ext {
                "ts" => "mp2t",
                ext => ext,
            };
            let bandwidth = if kind == "audio" { 128_000 } else { 1_000_000 };
            let _ = writeln!(
                text,
                "<AdaptationSet contentType=\"{kind}\" mimeType=\"{kind}/{sub}\"><Representation id=\"{i}\" \
                 bandwidth=\"{bandwidth}\"><BaseURL>_t{i}.{}</BaseURL></Representation></AdaptationSet>",
                t.ext
            );
        }
        text.push_str("</Period>\n</MPD>\n");
        Bytes::from(text)
    }

    fn master(&self) -> Bytes {
        let s = self.growing.tx.borrow();
        let main = s.tracks.iter().position(|t| t.role == "video").unwrap_or(0);
        let mut text = String::from("#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-INDEPENDENT-SEGMENTS\n");
        let mut audio = false;
        for (i, t) in s.tracks.iter().enumerate().filter(|&(i, _)| i != main) {
            audio = true;
            let _ = writeln!(
                text,
                "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"{}\",DEFAULT=YES,AUTOSELECT=YES,URI=\"_t{i}.m3u8\"",
                t.role
            );
        }
        let group = if audio { ",AUDIO=\"audio\"" } else { "" };
        let _ = writeln!(text, "#EXT-X-STREAM-INF:BANDWIDTH=1000000{group}\n_t{main}.m3u8");
        Bytes::from(text)
    }
}

fn view_of(s: &State) -> View {
    if s.tracks.iter().all(|t| t.streamable) {
        View::Hls
    } else if s.tracks.len() == 1 {
        View::File
    } else {
        View::Dash
    }
}

/// What a name beside the master playlist is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Name {
    /// `_t<track>.m3u8`
    Playlist(usize),
    /// `_t<track>.<ext>`: the track's whole file.
    File(usize),
    /// `_t<track>_init.mp4`
    Init(usize),
    /// `_t<track>_<entry>.<ext>`
    Segment(usize, usize),
}

fn parse_name(name: &str) -> Option<Name> {
    let rest = name.strip_prefix("_t")?;
    if let Some(track) = rest.strip_suffix(".m3u8") {
        return Some(Name::Playlist(track.parse().ok()?));
    }
    let (stem, _ext) = rest.split_once('.')?;
    let Some((track, what)) = stem.split_once('_') else {
        return Some(Name::File(stem.parse().ok()?));
    };
    let track = track.parse().ok()?;
    Some(if what == "init" { Name::Init(track) } else { Name::Segment(track, what.parse().ok()?) })
}

impl Playable for GrowingStream {
    fn size(&self) -> BoxFuture<'_, io::Result<Option<u64>>> {
        if let Some(file) = self.file() {
            return Box::pin(async move { file.size().await });
        }
        let len = self.manifest().len() as u64;
        Box::pin(async move { Ok(Some(len)) })
    }

    fn read_from(&self, offset: u64) -> BoxStream<'static, io::Result<Bytes>> {
        if let Some(file) = self.file() {
            return file.read_from(offset);
        }
        let text = self.manifest();
        let from = usize::try_from(offset).unwrap_or(usize::MAX).min(text.len());
        futures_util::stream::once(async move { Ok(text.slice(from..)) }).boxed()
    }

    fn content_type(&self) -> &str {
        match self.growing.view() {
            View::Hls => PLAYLIST,
            View::Dash => "application/dash+xml",
            View::File => self.growing.tx.borrow().tracks.first().map_or("video/mp4", |t| type_of(t.ext)),
        }
    }

    fn part(&self, name: &str) -> Option<Arc<dyn Playable>> {
        let growing = self.growing.clone();
        let (track, entry) = match parse_name(name)? {
            Name::Playlist(track) => {
                growing.tx.borrow().tracks.get(track)?;
                return Some(Arc::new(MediaPlaylist { growing, track, text: Mutex::default() }));
            }
            Name::File(track) => {
                growing.tx.borrow().tracks.get(track)?;
                return Some(Arc::new(Landing::new(growing, track)));
            }
            Name::Init(track) => (track, None),
            Name::Segment(track, entry) => (track, Some(entry)),
        };
        let ext = growing.tx.borrow().tracks.get(track)?.ext;
        Some(Arc::new(Piece { growing, track, entry, content_type: type_of(ext) }))
    }
}

fn type_of(ext: &str) -> &'static str {
    content_type(&format!("x.{ext}"))
}

/// A track's whole file, read as its bytes land.
struct Landing {
    growing: Growing,
    track: usize,
    content_type: &'static str,
}

impl Landing {
    fn new(growing: Growing, track: usize) -> Self {
        let ext = growing.tx.borrow().tracks.get(track).map_or("mp4", |t| t.ext);
        Self { growing, track, content_type: type_of(ext) }
    }
}

impl Playable for Landing {
    /// Known once a whole resource's response says, or the download has ended; otherwise
    /// (segments, or a response without a length) served to its end without a length.
    fn size(&self) -> BoxFuture<'_, io::Result<Option<u64>>> {
        let track = self.track;
        let mut rx = self.growing.tx.subscribe();
        Box::pin(async move {
            let s = rx
                .wait_for(|s| s.ended || s.tracks.get(track).is_none_or(|t| !t.unanswered))
                .await
                .map_err(|_| io::Error::other("the download is gone"))?;
            let t = s.tracks.get(track).ok_or_else(|| io::Error::other("no such track"))?;
            Ok(t.expected.or_else(|| s.ended.then_some(t.landed)))
        })
    }

    fn read_from(&self, offset: u64) -> BoxStream<'static, io::Result<Bytes>> {
        let (rx, track) = (self.growing.tx.subscribe(), self.track);
        futures_util::stream::unfold((rx, offset), move |(mut rx, pos)| async move {
            let next = rx
                .wait_for(|s| s.ended || s.tracks.get(track).is_none_or(|t| t.landed > pos))
                .await
                .map_err(|_| io::Error::other("the download is gone"))
                .and_then(|s| {
                    let t = s.tracks.get(track).ok_or_else(|| io::Error::other("no such track"))?;
                    if pos >= t.landed {
                        return Ok(None);
                    }
                    let file = t.file.clone().ok_or_else(|| io::Error::other("the part file is gone"))?;
                    Ok(Some((file, usize::try_from(t.landed - pos).unwrap_or(usize::MAX).min(CHUNK))))
                });
            let read = match next {
                Ok(None) => return None,
                Ok(Some((file, want))) => {
                    tokio::task::spawn_blocking(move || read_exact_at(&file, want, pos))
                        .await
                        .map_err(io::Error::other)
                        .and_then(|r| r)
                }
                Err(e) => Err(e),
            };
            Some(match read {
                Ok(data) => {
                    let next = pos + data.len() as u64;
                    (Ok(data), (rx, next))
                }
                // Ends the stream after the error.
                Err(e) => (Err(e), (rx, u64::MAX)),
            })
        })
        .boxed()
    }

    fn content_type(&self) -> &str {
        self.content_type
    }
}

/// One track's playlist, as it is when first asked for.
struct MediaPlaylist {
    growing: Growing,
    track: usize,
    text: Mutex<Option<Bytes>>,
}

impl MediaPlaylist {
    /// Waits for a first segment while recording live, then writes the playlist.
    async fn text(&self) -> io::Result<Bytes> {
        if let Some(text) = self.text.lock().unwrap_or_else(PoisonError::into_inner).clone() {
            return Ok(text);
        }
        let mut rx = self.growing.tx.subscribe();
        let track = self.track;
        let s = rx
            .wait_for(|s| s.ended || s.tracks.get(track).is_none_or(|t| t.planned || t.done > 0))
            .await
            .map_err(|_| io::Error::other("the download is gone"))?;
        let t = s.tracks.get(track).ok_or_else(|| io::Error::other("no such track"))?;
        let name = |entry: &str| format!("_t{track}_{entry}.{}", t.ext);
        let listed = if t.planned { t.entries.len() } else { t.done };
        let longest = t.entries[..listed].iter().map(|e| e.duration).fold(1.0, f64::max);
        let mut text = format!(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:0\n",
            longest.ceil()
        );
        if t.planned {
            text.push_str("#EXT-X-PLAYLIST-TYPE:VOD\n");
        }
        if t.ext == "mp4" {
            let _ = writeln!(text, "#EXT-X-MAP:URI=\"{}\"", name("init"));
        }
        for (k, e) in t.entries[..listed].iter().enumerate() {
            let _ = writeln!(text, "#EXTINF:{:.3},\n{}", e.duration.max(0.001), name(&k.to_string()));
        }
        if t.planned || s.ended {
            text.push_str("#EXT-X-ENDLIST\n");
        }
        let text = Bytes::from(text);
        *self.text.lock().unwrap_or_else(PoisonError::into_inner) = Some(text.clone());
        Ok(text)
    }
}

impl Playable for MediaPlaylist {
    fn size(&self) -> BoxFuture<'_, io::Result<Option<u64>>> {
        Box::pin(async move { Ok(Some(self.text().await?.len() as u64)) })
    }

    fn read_from(&self, offset: u64) -> BoxStream<'static, io::Result<Bytes>> {
        let text = self.text.lock().unwrap_or_else(PoisonError::into_inner).clone().unwrap_or_default();
        let from = usize::try_from(offset).unwrap_or(usize::MAX).min(text.len());
        futures_util::stream::once(async move { Ok(text.slice(from..)) }).boxed()
    }

    fn content_type(&self) -> &str {
        PLAYLIST
    }
}

/// A track's initialisation section (`entry` `None`) or one of its segments; a read waits until
/// it's downloaded.
struct Piece {
    growing: Growing,
    track: usize,
    entry: Option<usize>,
    content_type: &'static str,
}

impl Piece {
    /// The file and where in it, once written; an error if it never will be.
    async fn place(&self) -> io::Result<(Arc<std::fs::File>, u64, u64)> {
        let mut rx = self.growing.tx.subscribe();
        let (track, entry) = (self.track, self.entry);
        let at = |s: &State| {
            let t = s.tracks.get(track)?;
            let at = match entry {
                None => t.init.map(|len| (0, len)),
                Some(k) => t.entries.get(k)?.at,
            };
            Some((t.file.clone()?, at?))
        };
        let s = rx
            .wait_for(|s| s.ended || at(s).is_some())
            .await
            .map_err(|_| io::Error::other("the download is gone"))?;
        let (file, (offset, len)) =
            at(&s).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "not downloaded"))?;
        Ok((file, offset, len))
    }
}

impl Playable for Piece {
    fn size(&self) -> BoxFuture<'_, io::Result<Option<u64>>> {
        Box::pin(async move { Ok(Some(self.place().await?.2)) })
    }

    fn read_from(&self, offset: u64) -> BoxStream<'static, io::Result<Bytes>> {
        let piece = Self {
            growing: self.growing.clone(),
            track: self.track,
            entry: self.entry,
            content_type: self.content_type,
        };
        futures_util::stream::once(async move {
            let (file, start, len) = piece.place().await?;
            Ok::<_, io::Error>((file, start + offset.min(len), start + len))
        })
        .flat_map(|placed| match placed {
            Err(e) => futures_util::stream::once(async move { Err(e) }).boxed(),
            Ok((file, pos, end)) => {
                futures_util::stream::unfold((file, pos, end), |(file, pos, end)| async move {
                    if pos >= end {
                        return None;
                    }
                    let want = usize::try_from(end - pos).unwrap_or(usize::MAX).min(CHUNK);
                    let reader = Arc::clone(&file);
                    let read = tokio::task::spawn_blocking(move || read_exact_at(&reader, want, pos)).await;
                    match read.map_err(io::Error::other).and_then(|r| r) {
                        Ok(data) => {
                            let next = pos + data.len() as u64;
                            Some((Ok(data), (file, next, end)))
                        }
                        Err(e) => Some((Err(e), (file, end, end))),
                    }
                })
                .boxed()
            }
        })
        .boxed()
    }

    fn content_type(&self) -> &str {
        self.content_type
    }
}

/// `len` bytes at `offset`, leaving the handle's position alone.
fn read_exact_at(file: &std::fs::File, len: usize, offset: u64) -> io::Result<Bytes> {
    let mut buf = vec![0; len];
    let mut filled = 0;
    while filled < len {
        let at = offset + filled as u64;
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::read_at(file, &mut buf[filled..], at)?;
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_read(file, &mut buf[filled..], at)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the part file is short"));
        }
        filled += n;
    }
    Ok(Bytes::from(buf))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(parse_name("_t0.m3u8"), Some(Name::Playlist(0)));
        assert_eq!(parse_name("_t1_init.mp4"), Some(Name::Init(1)));
        assert_eq!(parse_name("_t1_12.ts"), Some(Name::Segment(1, 12)));
        assert_eq!(parse_name("_t1.webm"), Some(Name::File(1)));
        assert_eq!(parse_name("film.m3u8"), None);
    }
}
