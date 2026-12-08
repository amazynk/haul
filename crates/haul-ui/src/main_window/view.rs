//! Shapes a [`Snapshot`] into the Slint structs the main window draws.

use std::{
    fmt::Write as _,
    path::{Path, PathBuf},
};

use haul_ipc::{
    BalerStatus, Bottleneck, BulkPolicy, CHECKSUM_MISMATCH, DUPLICATE, DuplicateReason, HookOutcome,
    INFECTED, Kind, LOGIN_FAILED, LOGIN_NEEDED, LiveRecording, MediaSpec, Msg, PlaylistEntry, Priority,
    ScanResult, Snapshot, State, StreamFormat, TaskView, TorrentStats, UnpackState,
};
use haul_types::TaskId;
use haul_ui_markup::main::{
    Badge, Detail, EntryRow, FileRow, FormatRow, LaneRow, MapTone, PageFind, RowData, Seg, Stat, Tone,
};
use slint::{ModelRc, SharedString, VecModel};

use super::{
    category::Category,
    format,
    history::{History, SAMPLES},
    library::{self, Seen},
};
use crate::i18n::{tr, trn};

/// Cells in a torrent piece grid.
const PIECE_CELLS: usize = 64;
/// Seconds shown by a row sparkline.
const SPARK_SAMPLES: usize = 30;
/// Torrent files listed in the detail panel; the rest are counted.
const MAX_FILES: usize = 200;

/// What rows need besides the task: the clock and the host's seeding goal.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Context {
    /// Unix seconds.
    pub now: u64,
    pub seed_ratio: Option<f32>,
}

/// The view the main window shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Filter {
    /// Finished items, by day.
    Library,
    /// Finished items not looked at yet.
    New,
    /// Everything not finished, by what it needs.
    Saving,
    /// The programs Haul works with.
    Tools,
    /// A playlist's page: what it saved and how it's checked.
    Group(u64),
}

impl Filter {
    pub(super) fn from_key(key: &str) -> Self {
        match key {
            "new" => Self::New,
            "saving" => Self::Saving,
            "tools" => Self::Tools,
            other => {
                other.strip_prefix("group:").and_then(|id| id.parse().ok()).map_or(Self::Library, Self::Group)
            }
        }
    }

    /// Shows this task: the library and New show finished items, Saving the rest.
    fn matches(self, task: &TaskView, chip: Option<Category>, seen: &Seen) -> bool {
        match self {
            Self::Library => {
                task.state == State::Done && chip.is_none_or(|c| Category::of(task.display_name()) == c)
            }
            Self::New => seen.in_new(task),
            Self::Saving => library::in_saving(task),
            Self::Tools => false,
            Self::Group(id) => task.group.as_ref().is_some_and(|g| g.id == id),
        }
    }

    pub(super) fn key(self) -> String {
        match self {
            Self::Library => "library".to_owned(),
            Self::New => "new".to_owned(),
            Self::Saving => "saving".to_owned(),
            Self::Tools => "tools".to_owned(),
            Self::Group(id) => format!("group:{id}"),
        }
    }

    pub(super) fn heading(self) -> String {
        match self {
            Self::New => tr!("New"),
            Self::Saving => tr!("Saving"),
            Self::Tools => tr!("Tools"),
            Self::Library | Self::Group(_) => tr!("Library"),
        }
    }
}

fn is_live(state: &State) -> bool {
    matches!(state, State::Running | State::Probing | State::Throttled(_))
}

/// Link previews leave the current view in place. Only a search term filters its contents.
pub(super) fn is_search(text: &str) -> bool {
    let text = text.trim();
    !text.is_empty() && !text.lines().any(looks_like_url)
}

/// Tasks shown under `filter` (and the library's `chip`) whose name, link or page contains `query`.
pub(super) fn visible<'a>(
    snap: &'a Snapshot,
    filter: Filter,
    chip: Option<Category>,
    query: &str,
    seen: &Seen,
) -> Vec<&'a TaskView> {
    let query = query.trim().to_lowercase();
    let searching = is_search(&query);
    snap.tasks
        .iter()
        .filter(|t| filter.matches(t, chip, seen))
        .filter(|t| {
            !searching
                || t.display_name().to_lowercase().contains(&query)
                || t.url.to_lowercase().contains(&query)
                || t.origin.page.as_ref().is_some_and(|p| p.to_lowercase().contains(&query))
        })
        .collect()
}

pub(super) fn looks_like_url(text: &str) -> bool {
    let text = text.trim();
    text.starts_with("magnet:")
        || text.split_once("://").is_some_and(|(s, rest)| !s.is_empty() && !rest.is_empty())
}

/// Something pasted, typed or dropped that can become a download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Input {
    Link(String),
    Torrent(PathBuf),
}

/// Every link and `.torrent` file (a path or `file://` URI) in the text, one per line.
pub(super) fn inputs(text: &str) -> Vec<Input> {
    let mut out = Vec::new();
    for line in text.lines().map(str::trim) {
        let path =
            line.strip_prefix("file://").map_or_else(|| PathBuf::from(line), |p| PathBuf::from(unescape(p)));
        if is_torrent(&path) && path.is_absolute() {
            out.push(Input::Torrent(path));
        } else {
            out.extend(line_links(line).into_iter().map(|s| Input::Link(s.to_owned())));
        }
    }
    out
}

pub(super) fn is_torrent(path: &Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("torrent"))
}

/// Decodes `%XX` escapes in a `file://` URI's path.
fn unescape(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok());
        match (bytes[i], hex.and_then(|h| u8::from_str_radix(h, 16).ok())) {
            (b'%', Some(b)) => {
                out.push(b);
                i += 3;
            }
            (b, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Lines of `text` that look like links.
pub(super) fn links(text: &str) -> Vec<String> {
    text.lines().map(str::trim).flat_map(line_links).map(String::from).collect()
}

// Pasting several lines into the one-line search field separates them with spaces. A single
// unescaped filename can also contain spaces, so split only when there is a second link.
fn line_links(line: &str) -> Vec<&str> {
    if !looks_like_url(line) {
        return Vec::new();
    }
    let mut words = line.split_whitespace();
    if words.clone().skip(1).any(looks_like_url) {
        words.by_ref().filter(|s| looks_like_url(s)).collect()
    } else {
        vec![line]
    }
}

/// What the add dialog's text comes to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Batch {
    /// One line with a range or choices, and the links it makes.
    Pattern(String, Vec<String>),
    /// Links, one or more per line.
    List(Vec<String>),
}

impl Batch {
    pub(super) fn links(&self) -> &[String] {
        match self {
            Self::Pattern(_, links) | Self::List(links) => links,
        }
    }
}

/// Reads the add dialog's text: a batch pattern like `file[001-120].zip` on its own line, or a
/// list of links (`#` comments skipped). Lines that hold no link are an error.
pub(super) fn batch(text: &str) -> Result<Batch, String> {
    let lines: Vec<&str> =
        text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).collect();
    if let [line] = lines[..]
        && looks_like_url(line)
        && line.contains(['[', '{'])
    {
        match haul_rules::expand(line) {
            Ok(urls) if urls.len() > 1 => return Ok(Batch::Pattern(line.to_owned(), urls)),
            Ok(_) => {}
            Err(haul_rules::PatternError::TooMany) => {
                return Err(tr!("That pattern makes more than {} links.", haul_rules::MAX_EXPANSION));
            }
            Err(haul_rules::PatternError::BadRange(range)) => {
                return Err(tr!("[{}] isn't a range Haul understands, like [1-20] or [a-f].", range));
            }
            Err(haul_rules::PatternError::Unclosed) => {
                return Err(tr!("A brace in the pattern isn't closed."));
            }
        }
    }
    let stray = lines.iter().filter(|l| haul_rules::parse_links(l).is_empty()).count();
    if stray > 0 {
        return Err(trn!(
            "{n} line isn't a link; use one link per line.",
            "{n} lines aren't links; use one link per line.",
            stray
        ));
    }
    Ok(Batch::List(haul_rules::parse_links(text)))
}

/// The add dialog's note on its text: how many links, or what's wrong. Empty for one link.
pub(super) fn batch_note(text: &str) -> String {
    match batch(text) {
        Ok(Batch::Pattern(_, links)) => {
            let (first, last) =
                (links.first().map_or("", |l| link_tail(l)), links.last().map_or("", |l| link_tail(l)));
            format!("{} · {first} … {last}", trn!("{n} link", "{n} links", links.len()))
        }
        Ok(Batch::List(links)) if links.len() > 1 => trn!("{n} link", "{n} links", links.len()),
        Err(e) if text.lines().count() > 1 || text.contains(['[', '{']) => e,
        // One link, or a half-typed one, needs no note.
        Ok(Batch::List(_)) | Err(_) => String::new(),
    }
}

/// The last part of a link's path, for showing where a pattern starts and ends.
fn link_tail(link: &str) -> &str {
    let path = link.split(['?', '#']).next().unwrap_or(link);
    path.rsplit('/').next().filter(|t| !t.is_empty()).unwrap_or(link)
}

/// One web page link (not a file), where yt-dlp may find a video, or an HLS/DASH manifest
/// Haul can look into itself.
pub(super) fn page_link(text: &str) -> Option<String> {
    let Ok(Batch::List(links)) = batch(text) else { return None };
    let [link] = &links[..] else { return None };
    let lower = link.to_ascii_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        return None;
    }
    // Public Zynk web-share links download directly via `/d/<id>`, not as video pages.
    if haul_zynk::resolve_share_url(link).is_some() {
        return None;
    }
    let tail =
        link_tail(link.split_once("://").map_or(link, |(_, rest)| rest.split_once('/').map_or("", |p| p.1)));
    let ext = tail.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    let page = match ext.as_deref() {
        None => true,
        Some(e) => ["html", "htm", "php", "asp", "aspx", "jsp", "m3u8", "mpd"].contains(&e) || e.len() > 5,
    };
    page.then(|| link.clone())
}

/// What getting yt-dlp is doing, for the add dialog and Settings; empty when nothing.
pub(crate) fn ytdlp_job(status: &haul_ipc::YtdlpStatus) -> String {
    match status.job {
        None => String::new(),
        Some(haul_ipc::YtdlpJob::Downloading { done, total: Some(total) }) if total > 0 => {
            #[expect(clippy::cast_precision_loss, clippy::cast_possible_truncation, reason = "display only")]
            let share = (done as f64 / total as f64).min(1.0) as f32;
            tr!("Downloading yt-dlp · {}", format::percent(share))
        }
        Some(haul_ipc::YtdlpJob::Downloading { done, .. }) => {
            tr!("Downloading yt-dlp · {}", format::bytes(done))
        }
        Some(haul_ipc::YtdlpJob::Verifying) => tr!("Checking the download…"),
        Some(haul_ipc::YtdlpJob::Updating) => tr!("Updating yt-dlp…"),
    }
}

/// The add dialog's id for a manifest's best variant.
pub(super) const BEST_VARIANT: &str = "best";

/// The media to add a found video as: a manifest with its variant, or a page's yt-dlp format;
/// `record_mins` (0: until stopped) limits a live recording.
pub(super) fn found_media(info: &haul_ipc::PageInfo, format_id: &str, record_mins: i32) -> Option<MediaSpec> {
    let record_secs = u64::try_from(record_mins).ok().filter(|&m| m > 0 && info.live).map(|m| m * 60);
    let spec = match info.stream {
        Some(format) => MediaSpec::new(format, format_id.parse().ok()),
        None if format_id.is_empty() => return None,
        None => {
            MediaSpec { format_id: Some(format_id.to_owned()), ..MediaSpec::new(StreamFormat::Page, None) }
        }
    };
    Some(MediaSpec { record_secs, ..spec })
}

/// What yt-dlp found, for the add dialog.
pub(super) fn page_find(page: Option<&haul_ipc::PageMedia>) -> PageFind {
    let Some(page) = page else { return PageFind::default() };
    let url = page.url.as_str().into();
    match &page.result {
        None => PageFind { state: 1, url, ..PageFind::default() },
        Some(Err(why)) => PageFind {
            state: 3,
            url,
            error: if why.id == "ytdlp-missing" {
                tr!("Finding video on web pages needs yt-dlp, which isn't installed.")
            } else {
                tr!("Couldn't find a video on this page: {}", crate::i18n::msg(why))
            }
            .into(),
            ytdlp_missing: why.id == "ytdlp-missing",
            ..PageFind::default()
        },
        Some(Ok(info)) if info.playlist.is_some() => playlist_find(page, info),
        Some(Ok(info)) if info.formats.is_empty() && info.best.is_none() && info.stream.is_none() => {
            PageFind {
                state: 3,
                url,
                error: tr!("There's no video on this page that Haul can download.").into(),
                ..PageFind::default()
            }
        }
        Some(Ok(info)) => {
            // A manifest's best variant is the one picked when none is named.
            let (best, detail) = match info.stream {
                Some(_) => (BEST_VARIANT.to_owned(), String::new()),
                None => (info.best.clone().unwrap_or_default(), info.best.clone().unwrap_or_default()),
            };
            let mut rows = vec![FormatRow {
                id: best.as_str().into(),
                label: tr!("Best available").into(),
                detail: detail.into(),
            }];
            rows.extend(info.formats.iter().rev().filter(|f| f.id != best).map(format_row));
            let mut facts = Vec::new();
            if info.live {
                facts.push(tr!("Live"));
            }
            facts.extend(info.duration.filter(|_| !info.live).map(format::duration));
            facts.push(trn!("{n} format", "{n} formats", info.formats.len().max(1)));
            PageFind {
                state: 2,
                url,
                title: info.title.clone().unwrap_or_else(|| link_tail(&page.url).to_owned()).into(),
                info: facts.join(" · ").into(),
                error: SharedString::new(),
                formats: model(rows),
                best: best.into(),
                live: info.live,
                ..PageFind::default()
            }
        }
    }
}

/// A playlist in the add dialog; the picker's state is filled in by [`Picker::apply`].
fn playlist_find(page: &haul_ipc::PageMedia, info: &haul_ipc::PageInfo) -> PageFind {
    let p = info.playlist.as_ref();
    let bulk = p.is_some_and(|p| p.policy == BulkPolicy::Allowed);
    let site = p.map_or_default(|p| p.site.clone());
    let info_text = if bulk {
        let n = p.map_or(0, |p| p.entries.len());
        format!("{site} · {}", trn!("{n} video", "{n} videos", n))
    } else {
        site.clone()
    };
    PageFind {
        state: 2,
        url: page.url.as_str().into(),
        title: info.title.clone().unwrap_or_else(|| link_tail(&page.url).to_owned()).into(),
        info: info_text.into(),
        playlist: true,
        bulk,
        policy_note: if bulk {
            SharedString::new()
        } else {
            let reason = p.map_or_default(|p| crate::i18n::text_in(&p.reason_id, &p.reason));
            format!("{} {reason}", tr!("Haul doesn't download whole playlists or channels from {}.", site))
                .into()
        },
        policy_source: p.and_then(|p| p.source.clone()).unwrap_or_default().into(),
        ..PageFind::default()
    }
}

/// The playlist picker's choices, kept while the add dialog shows one playlist.
#[derive(Debug, Default)]
pub(super) struct Picker {
    pub(super) url: String,
    /// Chosen videos by id.
    chosen: std::collections::HashSet<String>,
    only_new: bool,
    from: String,
    to: String,
    max: String,
    quality: i32,
    /// Watch it for new videos, and how often (an index into [`WATCH_EVERY`]).
    watch: bool,
    every: i32,
}

/// How often a watched playlist is checked, by choice: every 6 hours, daily, weekly.
const WATCH_EVERY: [u64; 3] = [6 * 3600, haul_ipc::WATCH_DAILY, 7 * haul_ipc::WATCH_DAILY];

/// The interval for a choice; daily for anything else.
pub(super) fn watch_every(choice: i32) -> u64 {
    usize::try_from(choice).ok().and_then(|i| WATCH_EVERY.get(i).copied()).unwrap_or(haul_ipc::WATCH_DAILY)
}

/// The choice nearest an interval.
pub(super) fn every_choice(secs: u64) -> i32 {
    let at = WATCH_EVERY.iter().position(|&e| secs <= e).unwrap_or(WATCH_EVERY.len() - 1);
    i32::try_from(at).unwrap_or(1)
}

/// yt-dlp format selectors for the picker's qualities: best, ≤1080p, ≤720p, ≤480p, audio.
const QUALITIES: [Option<&str>; 5] = [
    None,
    Some("bv*[height<=1080]+ba/b[height<=1080]"),
    Some("bv*[height<=720]+ba/b[height<=720]"),
    Some("bv*[height<=480]+ba/b[height<=480]"),
    Some("ba/b"),
];

impl Picker {
    /// Everything new is chosen at first; "only new" is on when something was seen before.
    pub(super) fn new(url: &str, entries: &[PlaylistEntry]) -> Self {
        Self {
            url: url.to_owned(),
            chosen: entries.iter().filter(|e| !e.seen).map(|e| e.id.clone()).collect(),
            only_new: entries.iter().any(|e| e.seen),
            every: 1,
            ..Self::default()
        }
    }

    pub(super) fn set_watch(&mut self, on: bool, every: i32) {
        self.watch = on;
        self.every = every.clamp(0, 2);
    }

    /// The watch to ask for, with the "at most" typed as its limit per check.
    pub(super) fn watch(&self) -> Option<haul_ipc::Watch> {
        self.watch.then(|| haul_ipc::Watch {
            every: watch_every(self.every),
            max: self.max.parse::<u32>().ok().filter(|&m| m > 0),
        })
    }

    pub(super) fn filter(&mut self, only_new: bool, from: &str, to: &str, max: &str) {
        self.only_new = only_new;
        from.trim().clone_into(&mut self.from);
        to.trim().clone_into(&mut self.to);
        max.trim().clone_into(&mut self.max);
    }

    pub(super) fn quality(&mut self, q: i32) {
        self.quality = q.clamp(0, 4);
    }

    /// Entries passing the filters, in order. Entries without a date pass date filters.
    pub(super) fn shown<'a>(&self, entries: &'a [PlaylistEntry]) -> Vec<&'a PlaylistEntry> {
        let (from, to) = (ymd(&self.from), ymd(&self.to));
        let max = self.max.parse::<usize>().ok().filter(|&m| m > 0).unwrap_or(usize::MAX);
        entries
            .iter()
            .filter(|e| !self.only_new || !e.seen)
            .filter(|e| {
                e.date.as_deref().is_none_or(|d| {
                    from.as_deref().is_none_or(|f| d >= f) && to.as_deref().is_none_or(|t| d <= t)
                })
            })
            .take(max)
            .collect()
    }

    pub(super) fn toggle(&mut self, entries: &[PlaylistEntry], shown_index: usize) {
        let Some(e) = self.shown(entries).get(shown_index).map(|e| e.id.clone()) else { return };
        if !self.chosen.remove(&e) {
            self.chosen.insert(e);
        }
    }

    pub(super) fn all(&mut self, entries: &[PlaylistEntry], on: bool) {
        let ids: Vec<String> = self.shown(entries).iter().map(|e| e.id.clone()).collect();
        for id in ids {
            if on {
                self.chosen.insert(id);
            } else {
                self.chosen.remove(&id);
            }
        }
    }

    /// The chosen videos among those shown, in order.
    pub(super) fn picked(&self, entries: &[PlaylistEntry]) -> Vec<PlaylistEntry> {
        self.shown(entries).into_iter().filter(|e| self.chosen.contains(&e.id)).cloned().collect()
    }

    pub(super) fn format(&self) -> Option<String> {
        QUALITIES.get(usize::try_from(self.quality).unwrap_or(0)).copied().flatten().map(str::to_owned)
    }

    /// Fills the picker part of the dialog.
    pub(super) fn apply(&self, find: &mut PageFind, entries: &[PlaylistEntry]) {
        let shown = self.shown(entries);
        let picked = shown.iter().filter(|e| self.chosen.contains(&e.id)).count();
        let bad_date = (!self.from.is_empty() && ymd(&self.from).is_none())
            || (!self.to.is_empty() && ymd(&self.to).is_none());
        find.chosen = if bad_date {
            tr!("Dates look like 2024-05-31.")
        } else {
            tr!("{} of {} chosen", picked, shown.len())
        }
        .into();
        find.entries = model(shown.iter().map(|e| entry_row(e, self.chosen.contains(&e.id))).collect());
        find.only_new = self.only_new;
        find.from_date = self.from.as_str().into();
        find.to_date = self.to.as_str().into();
        find.max_count = self.max.as_str().into();
        find.quality = self.quality;
        find.watch = self.watch;
        find.watch_every = self.every;
    }
}

/// `20240531` from `2024-05-31` (or `20240531`).
fn ymd(text: &str) -> Option<String> {
    let digits: String = text.chars().filter(char::is_ascii_digit).collect();
    let ok = digits.len() == 8 && text.chars().all(|c| c.is_ascii_digit() || c == '-');
    ok.then_some(digits)
}

fn entry_row(e: &PlaylistEntry, selected: bool) -> EntryRow {
    let mut info = Vec::new();
    info.extend(e.duration.map(format::duration));
    info.extend(e.size.map(format::bytes));
    info.extend(
        e.date.as_deref().filter(|d| d.len() == 8).map(|d| format!("{}-{}-{}", &d[..4], &d[4..6], &d[6..])),
    );
    if e.seen {
        info.push(tr!("downloaded before"));
    }
    EntryRow {
        title: e.title.clone().unwrap_or_else(|| e.id.clone()).into(),
        info: info.join(" · ").into(),
        selected,
        seen: e.seen,
    }
}

#[expect(clippy::cast_precision_loss, reason = "display only")]
fn format_row(f: &haul_ipc::PageFormat) -> FormatRow {
    let name = f.note.clone().or_else(|| f.height.map(|h| format!("{h}p"))).unwrap_or_else(|| f.ext.clone());
    let label = match (f.video, f.audio) {
        (true, false) => format!("{name} · {}", tr!("video only")),
        (false, true) => format!("{name} · {}", tr!("audio only")),
        _ => name,
    };
    let mut detail = vec![f.ext.clone()];
    if let (Some(w), Some(h)) = (f.width, f.height) {
        detail.push(format!("{w}×{h}"));
    }
    detail.extend(f.bitrate.map(|kbit| format!("{} Mbit/s", format::fixed(kbit as f64 / 1000.0, 1))));
    detail.extend(f.size.map(format::bytes));
    FormatRow { id: f.id.as_str().into(), label: label.into(), detail: detail.join(" · ").into() }
}

/// "All", plus each status that has tasks or is the current filter; empty ones are noise.
/// `moves` says whether the task can start sooner and later.
pub(super) fn row(task: &TaskView, history: &History, moves: (bool, bool), cx: Context) -> RowData {
    let fraction = task.fraction();
    let torrent = task.torrent.as_ref().filter(|_| task.kind == Kind::Torrent);
    let (status, short, tone, warn) = unpack_status(task).unwrap_or_else(|| status(task, torrent, cx));
    let remaining = task.size.map(|s| s.saturating_sub(task.done));
    let live = is_live(&task.state);
    let need = library::need(task);
    RowData {
        id: id_key(task.id),
        name: task.display_name().into(),
        torrent: torrent.is_some(),
        video: task.kind == Kind::Video,
        verified: task.verified == Some(true),
        size_text: size_text(task).into(),
        size_short: match (task.state == State::Done, task.size, fraction) {
            (true, Some(size), _) => format::bytes(size),
            (false, Some(_), Some(f)) => tr!("{} of {}", format::percent(f), total(task)),
            _ => format::bytes(task.done),
        }
        .into(),
        speed: if live { format::rate(task.rate.0) } else { "—".into() }.into(),
        eta: remaining
            .and_then(|r| format::eta(r, task.rate.0))
            .filter(|_| live)
            .unwrap_or_else(|| "—".into())
            .into(),
        status: status.into(),
        short: short.into(),
        tone,
        warn,
        map_tone: map_tone(&task.state),
        segs: model(segments(task)),
        pieces: model(torrent.map_or_default(pieces)),
        spark: spark(history, task.id).into(),
        can_toggle: can_toggle(task),
        paused: matches!(task.state, State::Paused | State::Failed(_)),
        has_folder: task.path.is_some(),
        can_up: moves.0,
        can_down: moves.1,
        tag: tag(task).into(),
        can_reorder: can_reorder(task),
        can_play: can_play(task),
        kind: library::kind_of(task),
        sub: library::sub(task).into(),
        need: need.0.into(),
        need_act: need.1.into(),
        live: live || seeding(task).is_some(),
    }
}

/// "↑ High · Overnight": priority and queue when they aren't the defaults.
fn tag(task: &TaskView) -> String {
    let priority = match task.priority {
        Priority::High => Some(format!("↑ {}", tr!("High"))),
        Priority::Low => Some(format!("↓ {}", tr!("Low"))),
        Priority::Normal => None,
    };
    let group = task.group.as_ref().map(|g| format!("▤ {}", g.title));
    group.into_iter().chain(priority).chain(task.queue.clone()).collect::<Vec<_>>().join(" · ")
}

/// A finished archive's row says how unpacking it goes.
fn unpack_status(task: &TaskView) -> Option<(String, String, Tone, bool)> {
    let u = task.unpack.as_ref().filter(|_| task.state == State::Done)?;
    Some(match &u.state {
        UnpackState::Offered | UnpackState::WaitingForParts(_) => return None,
        UnpackState::Queued => (tr!("Done · waiting to unpack"), tr!("Unpacking"), Tone::Violet, false),
        UnpackState::Running => (tr!("Unpacking with Baler…"), tr!("Unpacking"), Tone::Accent, false),
        UnpackState::PasswordNeeded | UnpackState::WrongPassword => {
            (tr!("Done · needs a password to unpack"), tr!("Password"), Tone::Warn, true)
        }
        UnpackState::Done { .. } => (tr!("Done · unpacked"), tr!("Unpacked"), Tone::Ok, false),
        UnpackState::Failed(why) => {
            (tr!("Done · couldn't unpack: {}", crate::i18n::msg(why)), tr!("Not unpacked"), Tone::Warn, true)
        }
    })
}

/// What the detail panel says about unpacking a finished archive.
pub(super) fn unpack(task: &TaskView, totals: &haul_ipc::Totals, d: &mut Detail) {
    let b = &totals.baler;
    let Some(u) = task.unpack.as_ref().filter(|_| task.state == State::Done) else { return };
    d.can_open_baler = b.gui;
    d.baler_note = if b.installing {
        tr!("Installing Baler…")
    } else {
        b.error.as_ref().map_or_default(|e| tr!("Baler: {}", crate::i18n::msg(e)))
    }
    .into();
    let name = |p: &Path| {
        p.file_name().map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into_owned())
    };
    let (code, text) = match &u.state {
        UnpackState::Offered if b.cli && u.count() > 1 => (
            1,
            trn!(
                "This torrent holds {n} archive. Baler can unpack it next to it.",
                "This torrent holds {n} archives. Baler can unpack each next to it, one after another.",
                u.count()
            ),
        ),
        UnpackState::Offered if b.cli => (
            1,
            tr!(
                "This is an archive. Baler can unpack it next to it, into a new folder if it holds several files."
            ),
        ),
        UnpackState::Offered if totals.settings.unpack.suggest_baler && !b.cli => (
            9,
            tr!(
                "Unpack archives with Baler, the free archiver for 60+ formats. Haul then offers to unpack downloads like this one."
            ),
        ),
        UnpackState::Offered => (0, String::new()),
        UnpackState::WaitingForParts(0) => {
            (2, tr!("One part of a split archive. It unpacks once the last part is here."))
        }
        UnpackState::WaitingForParts(n) => (
            2,
            trn!(
                "One part of a split archive, waiting for {n} more part.",
                "One part of a split archive, waiting for {n} more parts.",
                *n
            ),
        ),
        UnpackState::Queued => (3, tr!("Waiting for another archive to finish unpacking…")),
        UnpackState::Running if u.count() > 1 => {
            (4, tr!("Unpacking archive {} of {} with Baler…", u.unpacked + 1, u.count()))
        }
        UnpackState::Running => (4, tr!("Unpacking with Baler…")),
        UnpackState::PasswordNeeded => (5, tr!("This archive is locked. Enter its password to unpack it.")),
        UnpackState::WrongPassword => {
            (6, tr!("That password didn't open it (or the archive is damaged). Try again."))
        }
        UnpackState::Done { into, trashed, partly, seeding, trash_later } => {
            let several = u.count() > 1;
            let mut text = match into.as_deref() {
                Some(p) if several => {
                    trn!("Unpacked {n} archive in {}.", "Unpacked {n} archives in {}.", u.count(), name(p))
                }
                Some(p) => tr!("Unpacked into {}.", name(p)),
                None => tr!("Unpacked."),
            };
            if *partly {
                text = format!("{text} {}", tr!("Some files had unsafe names and were skipped."));
            }
            if *trashed {
                text = format!("{text} {}", tr!("The archive is in the Trash."));
            } else if *seeding && *trash_later {
                text = format!(
                    "{text} {}",
                    tr!("The archives stay while the torrent seeds, then go to the Trash.")
                );
            } else if *seeding && totals.settings.unpack.trash_archive {
                text = format!("{text} {}", tr!("The archives stay while the torrent seeds."));
            }
            d.unpack_into = into.as_ref().map_or_default(|p| p.display().to_string()).into();
            (7, text)
        }
        UnpackState::Failed(why) => (8, tr!("Couldn't unpack it: {}", crate::i18n::msg(why))),
    };
    let (code, text) = match code {
        0 if d.can_open_baler => (10, tr!("This is an archive. Baler can open it in its window.")),
        0 => return,
        _ => (code, text),
    };
    d.unpack = code;
    d.unpack_text = text.into();
}

/// Whether baler is installed, in words.
pub(crate) fn baler_text(b: &BalerStatus) -> String {
    if b.installing {
        tr!("Installing Baler…")
    } else if b.flatpak {
        tr!("Baler (Flatpak) is installed. Locked archives open in its window.")
    } else if b.cli {
        // The ordinary state needs no sentence.
        String::new()
    } else if b.gui {
        tr!("Baler's window is installed, but not its command line tool; archives open in Baler.")
    } else {
        tr!("Baler isn't installed. Haul uses it to unpack archives.")
    }
}

/// Waiting to start, so it can move within the queue.
fn can_reorder(task: &TaskView) -> bool {
    matches!(task.state, State::Queued | State::Paused)
}

/// Media that can play as it arrives: video and audio over the web, and torrents, not failed.
fn can_play(task: &TaskView) -> bool {
    let media = || matches!(Category::of(task.display_name()), Category::Video | Category::Audio);
    let kind = match task.kind {
        Kind::Torrent => {
            media()
                || task.torrent.as_ref().is_some_and(|t| {
                    t.files.iter().any(|f| {
                        matches!(Category::of(&f.path.to_string_lossy()), Category::Video | Category::Audio)
                    })
                })
        }
        Kind::Http => media(),
        // Served while its segments download, as the saved file, or (paused) as what it saved.
        Kind::Video => match task.state {
            State::Running | State::Throttled(_) | State::Done => true,
            State::Paused => task.done > 0,
            _ => false,
        },
    };
    kind && !matches!(task.state, State::Failed(_))
}

pub(crate) fn priority_index(p: Priority) -> i32 {
    match p {
        Priority::Low => 0,
        Priority::Normal => 1,
        Priority::High => 2,
    }
}

pub(crate) fn priority_of(i: i32) -> Priority {
    match i {
        0 => Priority::Low,
        2 => Priority::High,
        _ => Priority::Normal,
    }
}

/// Queued tasks in queue order; only these can be reordered.
pub(super) fn queued(snap: &Snapshot) -> Vec<TaskId> {
    snap.tasks.iter().filter(|t| t.state == State::Queued).map(|t| t.id).collect()
}

/// Move the selected queued items together, preserving their relative order.
pub(super) fn move_target(snap: &Snapshot, ids: &[TaskId], down: bool) -> Option<haul_ipc::Command> {
    let queue = queued(snap);
    let selected: std::collections::HashSet<_> = ids.iter().copied().collect();
    let to = if down {
        let end = queue.iter().rposition(|id| selected.contains(id))?;
        haul_ipc::Position::After(*queue.get(end + 1)?)
    } else {
        let start = queue.iter().position(|id| selected.contains(id))?;
        haul_ipc::Position::Before(*queue.get(start.checked_sub(1)?)?)
    };
    let ids = queue.into_iter().filter(|id| selected.contains(id)).collect();
    Some(haul_ipc::Command::Reorder { ids, to })
}

/// "Finished at 14:03 · took 3 min".
pub(super) fn finished<Tz: chrono::TimeZone>(task: &TaskView, now: &chrono::DateTime<Tz>) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let Some(at) = task.finished_at.filter(|_| task.state == State::Done) else { return String::new() };
    let when = crate::clock::describe(now, at);
    match at.checked_sub(task.added_at).filter(|_| task.added_at > 0) {
        Some(took) => tr!("Finished at {} · took {}", when, format::duration(took.max(1))),
        None => tr!("Finished at {}", when),
    }
}

pub(super) fn id_key(id: TaskId) -> SharedString {
    id.0.to_string().into()
}

pub(super) fn parse_id(key: &str) -> Option<TaskId> {
    key.parse().ok().map(TaskId)
}

/// Seeding counts as running: pausing it stops the upload (or the tries to start it).
fn can_toggle(task: &TaskView) -> bool {
    task.state != State::Done || seeding(task).is_some() || task.seed_retry.is_some()
}

fn seeding(task: &TaskView) -> Option<&TorrentStats> {
    task.torrent.as_ref().filter(|t| t.seeding && task.kind == Kind::Torrent)
}

/// The size, marked as an estimate while a video stream is still coming in.
pub(super) fn total(task: &TaskView) -> String {
    let size = format::bytes(task.size.unwrap_or(task.done));
    if task.kind == Kind::Video && task.state != State::Done { format!("~{size}") } else { size }
}

fn size_text(task: &TaskView) -> String {
    match task.size {
        Some(size) if task.state == State::Done => format::bytes(size),
        Some(_) => format!("{} / {}", format::bytes(task.done), total(task)),
        None => format::bytes(task.done),
    }
}

/// A failure reason in the shown language; the host's words when it had no message for it.
pub(super) fn reason(why: &Msg) -> String {
    crate::i18n::msg(why)
}

/// "0.42 / 1.00" toward the seeding goal, or just the ratio without one.
fn ratio_text(task: &TaskView, t: &TorrentStats, goal: Option<f32>) -> String {
    let now = format::fixed(ratio(task, t), 2);
    match goal.filter(|&g| g > 0.0) {
        Some(goal) => format!("{now} / {}", format::fixed(f64::from(goal), 2)),
        None => now,
    }
}

fn percent_of(task: &TaskView) -> String {
    task.fraction().map_or_default(format::percent)
}

/// Full status line, the short table form, its tone, and whether to show the warning icon.
fn status(task: &TaskView, torrent: Option<&TorrentStats>, cx: Context) -> (String, String, Tone, bool) {
    let rate = format::rate(task.rate.0);
    let eta = task.size.and_then(|s| format::eta(s.saturating_sub(task.done), task.rate.0));
    let left = eta.as_deref().map_or_default(|e| format!(" · {}", tr!("{} left", e)));
    if let Some(t) = seeding(task) {
        let ratio = ratio_text(task, t, cx.seed_ratio);
        return (
            format!("{} · ↑ {}", tr!("Seeding · ratio {}", ratio), format::rate(t.up.0)),
            tr!("Seeding"),
            Tone::Torrent,
            false,
        );
    }
    if let (State::Done, Some(retry)) = (&task.state, &task.seed_retry) {
        let wait = retry_wait(retry.at, cx.now);
        return (
            format!(
                "{} · {}",
                tr!("Seeding again {} (attempt {})", wait, retry.attempt),
                reason(&retry.reason)
            ),
            tr!("Seeding again {}", wait),
            Tone::Warn,
            true,
        );
    }
    if let (State::Queued, Some(retry)) = (&task.state, &task.retry) {
        let wait = retry_wait(retry.at, cx.now);
        return (
            format!("{} · {}", tr!("Retrying {} (attempt {})", wait, retry.attempt), reason(&retry.reason)),
            tr!("Retry {}", wait),
            Tone::Warn,
            true,
        );
    }
    match &task.state {
        State::Running if torrent.is_some() => {
            let t = torrent.map_or_default(|t| (t.up.0, t.seeds, t.peers, ratio(task, t)));
            (
                format!(
                    "↓ {rate}{} · {} · {} · {}",
                    if t.0 > 0 { format!("  ↑ {}", format::rate(t.0)) } else { String::new() },
                    trn!("{n} seed", "{n} seeds", t.1),
                    trn!("{n} peer", "{n} peers", t.2),
                    tr!("ratio {}", format::fixed(t.3, 2)),
                ),
                format!(
                    "{} · {}",
                    trn!("{n} seed", "{n} seeds", t.1),
                    tr!("ratio {}", format::fixed(t.3, 2))
                ),
                Tone::Torrent,
                false,
            )
        }
        State::Running if task.recording.is_some() => {
            let r = task.recording.unwrap_or_default();
            (format!("{} · {rate}", recording_text(r)), tr!("Live"), Tone::Normal, false)
        }
        State::Running => {
            let conns = task.connections;
            let noun = trn!("{n} connection", "{n} connections", conns);
            (format!("{rate} · {noun}{left}"), tr!("{} conn", conns), Tone::Normal, false)
        }
        State::Probing => (tr!("Asking the server about the file…"), tr!("Starting"), Tone::Accent, false),
        State::Throttled(code) => {
            let wait = task.wait_until.map(|at| retry_wait(at, cx.now));
            let slow = match &wait {
                Some(wait) => tr!("Server asked us to wait (HTTP {}) · trying again {}", code, wait),
                None => tr!("Server asked us to slow down (HTTP {})", code),
            };
            (
                // Nothing is coming in while every connection waits; no "—" for a speed.
                if task.rate.0 == 0 { slow } else { format!("{slow} · {rate}{left}") },
                wait.map_or_else(|| tr!("Throttled · {}", code), |w| tr!("Retry {}", w)),
                Tone::Warn,
                true,
            )
        }
        State::Queued => (tr!("Queued · {}", percent_of(task)), tr!("Queued"), Tone::Violet, false),
        State::Paused => (tr!("Paused · {}", percent_of(task)), tr!("Paused"), Tone::Muted, false),
        State::Done => (tr!("Done · {}", size_text(task)), tr!("Done"), Tone::Muted, false),
        State::Failed(error) => {
            let at = percent_of(task);
            let tail =
                if at.is_empty() { String::new() } else { format!(" · {}", tr!("stopped at {}", at)) };
            let said =
                [LOGIN_NEEDED, LOGIN_FAILED, CHECKSUM_MISMATCH, DUPLICATE].contains(&error.id.as_str());
            let short = if said || prompts(&task.state) { reason(error) } else { tr!("Failed") };
            let tone = if prompts(&task.state) || error.id == DUPLICATE { Tone::Warn } else { Tone::Bad };
            (format!("{}{tail}", reason(error)), short, tone, true)
        }
    }
}

/// Failed for want of something the user can give here: a login or a key's passphrase.
fn prompts(state: &State) -> bool {
    state.needs_login() || state.needs_passphrase()
}

/// Whether the community is offered beside a failure. Not when the person holds the answer (a
/// login, a passphrase, a duplicate, a flagged file), and not when the site is refusing access:
/// Haul doesn't get around that, and asking doesn't either.
fn offers_help(state: &State) -> bool {
    let State::Failed(error) = state else { return false };
    let theirs = [DUPLICATE, INFECTED, LOGIN_NEEDED, LOGIN_FAILED, haul_ipc::Failure::Forbidden.id()];
    let refused = ["ytdlp-drm", "ytdlp-private", "ytdlp-sign-in", "ytdlp-geo", "ytdlp-rate-limited"];
    let id = error.id.as_str();
    !prompts(state) && !theirs.contains(&id) && !refused.contains(&id)
}

/// "in 12 s", or "now" once it's due.
fn retry_wait(at: u64, now: u64) -> String {
    match at.saturating_sub(now) {
        0 => tr!("now"),
        secs => tr!("in {}", format::duration(secs)),
    }
}

#[expect(clippy::cast_precision_loss, reason = "display only")]
fn ratio(task: &TaskView, t: &TorrentStats) -> f64 {
    if task.done == 0 { 0.0 } else { t.uploaded as f64 / task.done as f64 }
}

fn map_tone(state: &State) -> MapTone {
    match state {
        State::Done => MapTone::Done,
        s if is_live(s) => MapTone::Live,
        _ => MapTone::Idle,
    }
}

#[expect(clippy::cast_precision_loss, clippy::cast_possible_truncation, reason = "fractions for drawing")]
fn segments(task: &TaskView) -> Vec<Seg> {
    if task.kind == Kind::Torrent {
        return Vec::new();
    }
    let total = task.size.or_else(|| task.lanes.iter().map(|l| l.end).max()).filter(|&t| t > 0);
    let Some(total) = total else { return Vec::new() };
    let frac = |b: u64| (b as f64 / total as f64) as f32;
    if task.lanes.is_empty() {
        // Without lanes, show what is done as one contiguous bar.
        return vec![Seg { x: 0.0, w: frac(task.done.min(total)), conn: -1, glow: false }];
    }
    let live = is_live(&task.state);
    task.lanes
        .iter()
        .filter(|l| l.cursor > l.start || l.conn.is_some())
        .map(|l| Seg {
            x: frac(l.start),
            w: frac(l.cursor.saturating_sub(l.start)),
            conn: l.conn.map_or(-1, |c| i32::try_from(c).unwrap_or(i32::MAX)),
            glow: live && l.conn.is_some() && l.cursor < l.end,
        })
        .collect()
}

/// Fraction of each grid cell's pieces we have.
#[expect(clippy::cast_precision_loss, reason = "fractions for drawing")]
fn pieces(t: &TorrentStats) -> Vec<f32> {
    let count = usize::try_from(t.piece_count).unwrap_or(0);
    if count == 0 {
        return Vec::new();
    }
    let have = |i: usize| t.pieces.get(i / 8).is_some_and(|b| b >> (i % 8) & 1 == 1);
    let cells = count.min(PIECE_CELLS);
    (0..cells)
        .map(|c| {
            let (a, b) = (c * count / cells, ((c + 1) * count / cells).max(c * count / cells + 1));
            (a..b).filter(|&i| have(i)).count() as f32 / (b - a) as f32
        })
        .collect()
}

/// SVG path through `values`, right-aligned in a `w` x `h` box over `slots` samples.
#[expect(clippy::cast_precision_loss, reason = "drawing coordinates")]
fn polyline(values: &[u64], slots: usize, w: f32, h: f32) -> Option<(String, f32)> {
    let max = values.iter().copied().max().filter(|&m| m > 0)? as f32;
    let step = w / (slots.max(2) - 1) as f32;
    let offset = slots.saturating_sub(values.len());
    let mut path = String::new();
    let mut first_x = 0.0;
    for (i, &v) in values.iter().enumerate() {
        let x = (offset + i) as f32 * step;
        let y = h - 1.0 - (v as f32 / max) * (h - 3.0);
        if i == 0 {
            first_x = x;
        }
        let _ = write!(path, "{}{x:.1} {y:.1} ", if i == 0 { "M" } else { "L" });
    }
    Some((path, first_x))
}

fn spark(history: &History, id: TaskId) -> String {
    let all: Vec<u64> = history.samples(id).collect();
    let recent = &all[all.len().saturating_sub(SPARK_SAMPLES)..];
    polyline(recent, SPARK_SAMPLES, 100.0, 20.0).map_or_default(|(p, _)| p)
}

pub(super) fn detail(task: &TaskView, history: &History, cx: Context) -> Detail {
    let torrent = task.torrent.as_ref().filter(|_| task.kind == Kind::Torrent);
    let samples: Vec<u64> = history.samples(task.id).collect();
    let (line, area) = polyline(&samples, SAMPLES, 300.0, 70.0).map_or_default(|(line, x0)| {
        let area = format!("M{x0:.1} 70 L{} L300 70 Z", line.trim_start_matches('M'));
        (line, area)
    });
    let (note_title, note, warn) = note(task, torrent, cx);
    let site = host(task, None);
    let files = torrent.map_or_default(|t| t.files.as_slice());
    let mut d = Detail {
        id: id_key(task.id),
        name: task.display_name().into(),
        host: host(task, torrent).into(),
        url: task.url.as_str().into(),
        path: task.path.as_ref().map_or_default(|p| p.display().to_string()).into(),
        torrent: torrent.is_some(),
        badges: model(badges(task)),
        map_tone: map_tone(&task.state),
        segs: model(segments(task)),
        pieces: model(torrent.map_or_default(pieces)),
        stats: model(stats(task, torrent, cx)),
        stats_title: if torrent.is_some() {
            tr!("Sharing back")
        } else if task.recording.is_some() {
            tr!("Recording")
        } else {
            String::new()
        }
        .into(),
        seeding: seeding(task).is_some(),
        graph_line: line.into(),
        graph_area: area.into(),
        peak: samples.iter().max().map_or_default(|&m| tr!("peak {}", format::rate(m))).into(),
        lanes_title: tr!("Connections (one lane each)").into(),
        // A torrent's peers and upload are in the header and under "Sharing back"; a download
        // that isn't moving has no connections to show, and the bar above has what it kept.
        lanes: model(if torrent.is_some() || !is_live(&task.state) {
            Vec::new()
        } else {
            lanes(task, history)
        }),
        files: model(files.iter().take(MAX_FILES).map(file_row).collect()),
        files_title: match files.len() {
            n if n > MAX_FILES => tr!("Files, first {} of {}", MAX_FILES, n),
            n => trn!("{n} file", "{n} files", n),
        }
        .into(),
        note_title: note_title.into(),
        note: note.into(),
        warn,
        ask_help: offers_help(&task.state),
        can_toggle: can_toggle(task),
        paused: matches!(task.state, State::Paused | State::Failed(_)),
        has_folder: task.path.is_some(),
        can_refresh: task.kind == Kind::Http && matches!(task.state, State::Paused | State::Failed(_)),
        login: task.state.needs_login(),
        login_failed: task.state.failed_with(LOGIN_FAILED),
        login_host: site.into(),
        finished: SharedString::new(),
        passphrase: task.state.needs_passphrase(),
        priority: priority_index(task.priority),
        queue: task.queue.clone().unwrap_or_default().into(),
        can_reorder: can_reorder(task),
        can_up: false,
        can_down: false,
        limit: task.speed_limit.map_or_default(crate::speed::mb_text).into(),
        rules: if task.rules.is_empty() { String::new() } else { tr!("Rules: {}", task.rules.join(", ")) }
            .into(),
        verdict: task
            .diagnosis
            .as_ref()
            .filter(|_| is_live(&task.state))
            .map_or_default(|d| verdict(d.bottleneck))
            .into(),
        verdict_details: task
            .diagnosis
            .as_ref()
            .filter(|_| is_live(&task.state))
            .map_or_default(|d| d.details.clone())
            .into(),
        conn_notes: model(conn_notes(task)),
        duplicate: SharedString::new(),
        duplicate_of: SharedString::new(),
        can_allow: task.state.failed_with(DUPLICATE),
        safety: safety_text(task).into(),
        safety_warn: task.safety.as_ref().is_some_and(|s| {
            s.executable || matches!(s.scan, Some(ScanResult::Infected(_) | ScanResult::Failed(_)))
        }),
        hooks: hooks_text(task).into(),
        can_play: can_play(task),
        stream_url: task.stream_url.clone().unwrap_or_default().into(),
        zynk_text: zynk_status_text(task).into(),
        zynk_warn: matches!(task.zynk.as_ref().map(|z| &z.state), Some(haul_ipc::ZynkState::Failed(_))),
        zynk_link: match task.zynk.as_ref().map(|z| &z.state) {
            Some(haul_ipc::ZynkState::Done(Some(share_url))) => share_url.as_str().into(),
            _ => SharedString::new(),
        },
        ..Detail::default()
    };
    library::fill(&mut d, task);
    d
}

fn zynk_status_text(task: &TaskView) -> String {
    let Some(run) = &task.zynk else { return String::new() };
    match (&run.action, &run.state) {
        (haul_ipc::ZynkAction::SendTo(target), haul_ipc::ZynkState::Running) => {
            tr!("Sending to {} with Zynk…", target)
        }
        (haul_ipc::ZynkAction::SendTo(target), haul_ipc::ZynkState::Done(_)) => {
            tr!("Sent to {} with Zynk.", target)
        }
        (haul_ipc::ZynkAction::CreateWebLink, haul_ipc::ZynkState::Running) => {
            tr!("Creating a Zynk web-share link…")
        }
        (haul_ipc::ZynkAction::CreateWebLink, haul_ipc::ZynkState::Done(Some(_))) => {
            tr!("Zynk web-share link created.")
        }
        (haul_ipc::ZynkAction::CreateWebLink, haul_ipc::ZynkState::Done(None)) => {
            tr!("Shared via Zynk.")
        }
        (
            haul_ipc::ZynkAction::SendPrompt | haul_ipc::ZynkAction::SharePrompt,
            haul_ipc::ZynkState::Running,
        ) => {
            tr!("Handing off to Zynk…")
        }
        (
            haul_ipc::ZynkAction::SendPrompt | haul_ipc::ZynkAction::SharePrompt,
            haul_ipc::ZynkState::Done(_),
        ) => {
            tr!("Handed off to Zynk.")
        }
        (_, haul_ipc::ZynkState::Failed(err)) => tr!("Zynk failed: {}", err),
    }
}

/// The verdict on a slow download, in the shown language.
fn verdict(b: Bottleneck) -> String {
    match b {
        Bottleneck::ServerPerConnection => {
            tr!("The server limits each connection, so Haul opens more to make up for it.")
        }
        Bottleneck::ServerConnections => tr!("The server won't accept more connections than this."),
        Bottleneck::ServerTotal => tr!("The server sends no faster, however many connections Haul opens."),
        Bottleneck::Throttled => tr!("The server asked Haul to slow down; it tries again shortly."),
        Bottleneck::OurLimit => tr!("A speed limit set in Haul holds it back."),
        Bottleneck::Link => tr!("Your internet connection is the limit."),
        Bottleneck::Disk => tr!("The disk can't keep up with the network."),
        Bottleneck::Latency => tr!("The server is far away, so each request takes a while."),
        Bottleneck::Loss => tr!("Connections keep stalling; the route to the server is unreliable."),
        Bottleneck::Queue => tr!("Downloads above it in the queue get most of the bandwidth."),
        Bottleneck::Polite => tr!("Slowed down so other apps on your network stay responsive."),
    }
}

/// Slow connections dropped and endgame races, briefly.
fn conn_notes(task: &TaskView) -> Vec<SharedString> {
    let mut out = Vec::new();
    if let Some(last) = task.culls.last() {
        let n = task.culls.len();
        out.push(
            format!(
                "{} · {}",
                trn!("Dropped {n} slow connection", "Dropped {n} slow connections", n),
                tr!(
                    "last #{} at {} vs {} typical",
                    u64::from(last.conn) + 1,
                    format::rate(last.rate.0),
                    format::rate(last.median.0)
                )
            )
            .into(),
        );
    }
    if !task.helpers.is_empty() {
        let n = task.helpers.len();
        out.push(
            trn!(
                "Finishing: a second connection races {n} last piece",
                "Finishing: second connections race {n} last pieces",
                n
            )
            .into(),
        );
    }
    out
}

fn safety_text(task: &TaskView) -> String {
    let Some(s) = &task.safety else { return String::new() };
    let mut lines = Vec::new();
    if s.executable {
        lines.push(tr!("This file is a program or script. Only open it if you trust where it came from."));
    }
    match &s.scan {
        Some(ScanResult::Running) => lines.push(tr!("Checking it for viruses…")),
        Some(ScanResult::Infected(what)) => lines.push(tr!("The virus scanner flagged it: {}", what)),
        Some(ScanResult::Failed(why)) => lines.push(tr!("The virus scanner couldn't check it: {}", why)),
        // A clean result is the "Scanned" badge.
        Some(ScanResult::Clean) | None => {}
    }
    if s.marked && !lines.is_empty() {
        lines.push(tr!("Marked as downloaded from the internet."));
    }
    lines.join("\n")
}

fn hooks_text(task: &TaskView) -> String {
    task.hooks
        .iter()
        .map(|h| {
            let how = match &h.outcome {
                HookOutcome::Running => tr!("running"),
                HookOutcome::Exited(Some(0)) => tr!("done"),
                HookOutcome::Exited(Some(code)) => tr!("exited with code {}", code),
                HookOutcome::Exited(None) => tr!("stopped by a signal"),
                HookOutcome::TimedOut => tr!("took too long and was stopped"),
                HookOutcome::Failed(why) => tr!("couldn't start: {}", why),
            };
            format!("{} · {how}", h.program)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// What needs the other downloads: the task this one duplicates.
pub(super) fn duplicate(task: &TaskView, snap: &Snapshot, d: &mut Detail) {
    let Some(dup) = &task.duplicate else { return };
    let other = dup.of.and_then(|id| snap.tasks.iter().find(|t| t.id == id && t.id != task.id));
    let name = other.map(|t| t.display_name().to_owned());
    let text = match (dup.reason, name) {
        (DuplicateReason::SameLink, Some(n)) => tr!("This is the same link as {}.", n),
        (DuplicateReason::SameLink, None) => tr!("Haul already has this link."),
        (DuplicateReason::SameFile, _) => tr!("A file with this name is already in the folder."),
        (DuplicateReason::SameChecksum, Some(n)) => tr!("It has the same checksum as {}.", n),
        (DuplicateReason::SameChecksum, None) => tr!("It has the same checksum as a finished download."),
        (DuplicateReason::SameNameAndSize, Some(n)) => tr!("It has the same name and size as {}.", n),
        (DuplicateReason::SameNameAndSize, None) => {
            tr!("It has the same name and size as a finished download.")
        }
    };
    d.duplicate = text.into();
    d.duplicate_of = other.map_or_default(|t| id_key(t.id));
}

#[expect(clippy::cast_precision_loss, clippy::cast_possible_truncation, reason = "fraction for display")]
fn file_row(f: &haul_ipc::TorrentFile) -> FileRow {
    FileRow {
        name: f.path.display().to_string().into(),
        size: format::bytes(f.size).into(),
        fill: if f.size == 0 { 1.0 } else { (f.done as f64 / f.size as f64).min(1.0) as f32 },
    }
}

fn host(task: &TaskView, torrent: Option<&TorrentStats>) -> String {
    if let Some(t) = torrent {
        // The caption already says it's a torrent.
        return format!(
            "{} · {}",
            trn!("{n} seed", "{n} seeds", t.seeds),
            trn!("{n} peer", "{n} peers", t.peers)
        );
    }
    let rest = task.url.split_once("://").map_or(task.url.as_str(), |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    authority.rsplit('@').next().unwrap_or(authority).to_owned()
}

/// The download's state and what the checks found. What it is and how it travels are in the
/// caption, said once.
fn badges(task: &TaskView) -> Vec<Badge> {
    let mut out = Vec::new();
    let state = match &task.state {
        _ if seeding(task).is_some() => Some((tr!("Seeding"), Tone::Muted)),
        State::Queued if task.retry.is_some() => Some((tr!("Retrying"), Tone::Warn)),
        State::Queued => Some((tr!("Queued"), Tone::Violet)),
        State::Paused => Some((tr!("Paused"), Tone::Muted)),
        State::Throttled(_) => Some((tr!("Throttled"), Tone::Warn)),
        State::Failed(why) if prompts(&task.state) || why.id == DUPLICATE => Some((reason(why), Tone::Warn)),
        State::Failed(_) => Some((tr!("Failed"), Tone::Warn)),
        // Running and finished are the ordinary states; the pane already shows which.
        State::Done | State::Running | State::Probing => None,
    };
    out.extend(state.map(|(t, tone)| badge(&t, tone)));
    if task.recording.is_some() {
        out.push(badge(&tr!("Recording live"), Tone::Accent));
    }
    match task.verified {
        Some(true) => out.push(badge(&tr!("Verified"), Tone::Ok)),
        Some(false) => out.push(badge(&tr!("Checksum mismatch"), Tone::Bad)),
        None => {}
    }
    if let Some(safety) = &task.safety {
        match &safety.scan {
            Some(ScanResult::Clean) => out.push(badge(&tr!("Scanned"), Tone::Ok)),
            Some(ScanResult::Infected(_)) => out.push(badge(&tr!("Infected"), Tone::Bad)),
            _ => {}
        }
    }
    out
}

/// "Recording live · 12:34", with "of 1:00:00" when it stops by itself.
fn recording_text(r: LiveRecording) -> String {
    match r.limit {
        Some(limit) => tr!("Recording live · {} of {}", format::clock(r.secs), format::clock(limit)),
        None => tr!("Recording live · {}", format::clock(r.secs)),
    }
}

fn badge(text: &str, tone: Tone) -> Badge {
    Badge { text: text.into(), tone }
}

/// What the header's percent, size, rate and time left don't already say: a torrent's upload,
/// and how long a live recording has run.
fn stats(task: &TaskView, torrent: Option<&TorrentStats>, cx: Context) -> Vec<Stat> {
    if task.state == State::Done && seeding(task).is_none() {
        return Vec::new();
    }
    if let Some(t) = torrent {
        let up = if is_live(&task.state) || t.seeding { format::rate(t.up.0) } else { "—".into() };
        return vec![
            stat(&tr!("Uploaded"), format::bytes(t.uploaded)),
            stat(&tr!("Upload speed"), up),
            stat(&tr!("Ratio"), ratio_text(task, t, cx.seed_ratio)),
        ];
    }
    if let Some(r) = task.recording {
        let left = r.limit.map_or_else(|| tr!("Until stopped"), |l| format::clock(l.saturating_sub(r.secs)));
        return vec![stat(&tr!("Recorded"), format::clock(r.secs)), stat(&tr!("Time left"), left)];
    }
    Vec::new()
}

fn stat(label: &str, value: String) -> Stat {
    Stat { label: label.into(), value: value.into(), ..Stat::default() }
}

#[expect(clippy::cast_precision_loss, clippy::cast_possible_truncation, reason = "fractions for display")]
fn lanes(task: &TaskView, history: &History) -> Vec<LaneRow> {
    let total = task.size.or_else(|| task.lanes.iter().map(|l| l.end).max()).unwrap_or(0).max(1);
    let pct = |b: u64| b.saturating_mul(100) / total;
    let mut lanes: Vec<_> = task.lanes.iter().collect();
    lanes.sort_by_key(|l| (l.conn.is_none(), l.start));
    lanes
        .into_iter()
        .map(|l| {
            let span = l.end.saturating_sub(l.start).max(1);
            let finished = l.cursor >= l.end;
            // The host's own measure when it reports one, else an estimate from the cursor.
            let reported = (l.rate.0 > 0).then_some(l.rate.0);
            let rate = reported
                .or_else(|| l.conn.and_then(|c| history.lane_rate(task.id, c, l.start)))
                .filter(|_| is_live(&task.state));
            LaneRow {
                label: l.conn.map_or_else(|| "·".into(), |c| format!("#{}", u64::from(c) + 1)).into(),
                conn: l.conn.map_or(-1, |c| i32::try_from(c).unwrap_or(i32::MAX)),
                text: if finished {
                    tr!("Range done · {}", format::bytes(span))
                } else {
                    tr!("Bytes {}–{}% of file", pct(l.start), pct(l.end))
                }
                .into(),
                rate: rate.map_or_else(|| "—".into(), format::rate).into(),
                fill: (l.cursor.saturating_sub(l.start) as f64 / span as f64).min(1.0) as f32,
                dim: l.conn.is_none(),
            }
        })
        .collect()
}

fn note(task: &TaskView, torrent: Option<&TorrentStats>, cx: Context) -> (String, String, bool) {
    if seeding(task).is_some() {
        // The rate is in the numbers below.
        let text = match cx.seed_ratio.filter(|&g| g > 0.0) {
            Some(goal) => tr!(
                "Finished. It uploads to others until the ratio reaches {}, or you pause it.",
                format::fixed(f64::from(goal), 2)
            ),
            None => tr!("Finished. It uploads to others until you pause it."),
        };
        return (String::new(), text, false);
    }
    if let (State::Queued, Some(retry)) = (&task.state, &task.retry) {
        let text = tr!(
            "{}. Haul tries again {} (attempt {}).",
            reason(&retry.reason),
            retry_wait(retry.at, cx.now),
            retry.attempt
        );
        return (tr!("What went wrong"), text, true);
    }
    let text = match (&task.state, torrent) {
        // The numbers above say it; a sentence would only repeat them.
        (State::Running | State::Done, _) => String::new(),
        (State::Probing, _) => tr!("Asking the server about the file and whether it can resume."),
        (State::Throttled(code), _) => match task.wait_until {
            Some(at) => tr!(
                "The server answered HTTP {} and asked Haul to wait. It tries again {}.",
                code,
                retry_wait(at, cx.now)
            ),
            None => tr!("The server answered HTTP {}. Haul backs off and retries, staying polite.", code),
        },
        (State::Queued, _) => tr!("Waiting for a free slot. It starts when one opens."),
        (State::Paused, _) => tr!("You paused this. It keeps its place in the queue."),
        // The login, passphrase and duplicate cards say what is needed and take the answer.
        (State::Failed(_), _) if prompts(&task.state) => String::new(),
        (State::Failed(error), _) if error.id == DUPLICATE && task.duplicate.is_some() => String::new(),
        (State::Failed(error), _) if error.id == DUPLICATE => {
            tr!("Haul stopped this because it already has the file. Download it anyway below, or remove it.")
        }
        (State::Failed(error), _) if error.id == INFECTED => {
            tr!("The virus scanner flagged the finished file. Don't open it unless you're sure it's safe.")
        }
        (State::Failed(error), _) if error.id == CHECKSUM_MISMATCH => tr!(
            "The finished file doesn't match the checksum it was added with, so it may be damaged or not the file you expected. Resume to download it again."
        ),
        (State::Failed(error), _) => tr!("{}. Resume to try again from where it stopped.", reason(error)),
    };
    let warn = !text.is_empty() && matches!(task.state, State::Throttled(_) | State::Failed(_));
    (if warn { tr!("What went wrong") } else { String::new() }, text, warn)
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

#[cfg(test)]
mod tests {
    use haul_ipc::{LOGIN_NEEDED, Lane};
    use haul_types::Rate;
    use slint::Model;

    use super::*;

    fn http(id: u64, name: &str, state: State) -> TaskView {
        TaskView {
            id: TaskId(id),
            url: format!("https://user@cdn.example.com/files/{name}?sig=1"),
            name: Some(name.into()),
            kind: Kind::Http,
            state,
            size: Some(1000),
            done: 500,
            rate: Rate(250),
            connections: 2,
            lanes: vec![
                Lane { start: 0, cursor: 300, end: 500, conn: Some(0), rate: haul_types::Rate(0) },
                Lane { start: 500, cursor: 700, end: 1000, conn: Some(9), rate: haul_types::Rate(0) },
            ],
            added_at: 0,
            path: None,
            torrent: None,
            protocol: None,
            finished_at: None,
            verified: None,
            retry: None,
            ..Default::default()
        }
    }

    #[test]
    fn views_show_what_they_say() {
        let mut done = http(4, "d.zip", State::Done);
        done.finished_at = Some(50);
        let snap = Snapshot {
            tasks: vec![
                http(1, "a.iso", State::Running),
                http(2, "b.mp4", State::Paused),
                http(3, "c.pdf", State::Failed(Msg::text("Link expired"))),
                done,
            ],
            ..Snapshot::default()
        };
        let seen = Seen::default();
        assert_eq!(visible(&snap, Filter::Saving, None, "", &seen).len(), 3);
        assert_eq!(visible(&snap, Filter::Library, None, "", &seen).len(), 1);
        assert_eq!(visible(&snap, Filter::Library, Some(Category::Video), "", &seen).len(), 0);
        assert_eq!(visible(&snap, Filter::New, None, "", &seen).len(), 1);
        assert_eq!(visible(&snap, Filter::Saving, None, "C.P", &seen).len(), 1);
        assert_eq!(visible(&snap, Filter::Saving, None, "https://x.org/new.zip", &seen).len(), 3);
        assert_eq!(visible(&snap, Filter::Tools, None, "", &seen).len(), 0);
        assert_eq!(Filter::from_key("nope"), Filter::Library);
        assert_eq!(Filter::from_key("saving").key(), "saving");
    }

    #[test]
    fn pasted_urls() {
        let text = "https://a.org/x.iso\n  not a link \r\nmagnet:?xt=urn:btih:abc\nhttp://\n";
        assert_eq!(links(text), ["https://a.org/x.iso", "magnet:?xt=urn:btih:abc"]);
    }

    #[test]
    #[cfg_attr(windows, ignore = "the pasted paths are Unix paths")]
    fn pasted_torrent_files() {
        let text =
            "file:///home/me/My%20Files/a.torrent\n/tmp/b.TORRENT\nrelative.torrent\nmagnet:?xt=urn:btih:abc";
        assert_eq!(
            inputs(text),
            [
                Input::Torrent("/home/me/My Files/a.torrent".into()),
                Input::Torrent("/tmp/b.TORRENT".into()),
                Input::Link("magnet:?xt=urn:btih:abc".into()),
            ]
        );
    }

    fn torrent(state: State, seeding: bool) -> TaskView {
        TaskView {
            kind: Kind::Torrent,
            done: 1000,
            torrent: Some(TorrentStats {
                up: Rate(2_000),
                uploaded: 420,
                seeds: 3,
                peers: 5,
                pieces: vec![0xFF],
                piece_count: 8,
                seeding,
                files: vec![haul_ipc::TorrentFile { path: "disc/a.iso".into(), size: 800, done: 400 }],
            }),
            ..http(1, "debian", state)
        }
    }

    #[test]
    fn seeding_shows_ratio_against_the_goal() {
        let cx = Context { now: 0, seed_ratio: Some(1.0) };
        let row = row(&torrent(State::Done, true), &History::default(), (false, false), cx);
        assert!(row.status.starts_with("Seeding · ratio 0.42 / 1.00"), "{}", row.status);
        assert!(row.can_toggle && !row.paused);
        let open = Context { seed_ratio: None, ..cx };
        assert!(status(&torrent(State::Done, true), None, open).0.starts_with("Seeding · ratio 0.42 ·"));
        let done = row_status(&torrent(State::Done, false), cx);
        assert_eq!(done, "Done · 1 KB");
        // Seeding that couldn't start waits to try again, and can be stopped meanwhile.
        let waiting = TaskView {
            torrent: None,
            seed_retry: Some(haul_ipc::Retry {
                attempt: 2,
                at: 60,
                reason: Msg::new("seed-failed").with("error", "starting the BitTorrent session"),
            }),
            ..torrent(State::Done, false)
        };
        let waits = super::row(&waiting, &History::default(), (false, false), cx);
        assert_eq!(
            waits.status,
            "Seeding again in 1 min (attempt 2) · Seeding couldn't start: starting the BitTorrent session"
        );
        assert!(waits.can_toggle);

        let d = detail(&torrent(State::Done, true), &History::default(), cx);
        assert_eq!(d.files.row_count(), 1);
        assert_eq!(d.files.row_data(0).map(|f| f.fill), Some(0.5));
        let labels: Vec<String> = d.stats.iter().map(|s| s.label.to_string()).collect();
        assert_eq!(labels, ["Uploaded", "Upload speed", "Ratio"]);
        // The file is all here, so it opens like any finished one.
        assert!(d.seeding && !d.done);
    }

    fn row_status(task: &TaskView, cx: Context) -> String {
        row(task, &History::default(), (false, false), cx).status.into()
    }

    #[test]
    fn retry_counts_down() {
        let mut task = http(1, "a.iso", State::Queued);
        task.retry =
            Some(haul_ipc::Retry { attempt: 2, at: 1_012, reason: Msg::failure_text("connection reset") });
        let cx = Context { now: 1_000, seed_ratio: None };
        assert_eq!(row_status(&task, cx), "Retrying in 12 s (attempt 2) · The connection was lost");
        assert_eq!(
            row_status(&task, Context { now: 2_000, ..cx }),
            "Retrying now (attempt 2) · The connection was lost"
        );
        task.retry.as_mut().unwrap().reason = Msg::text("something odd");
        assert_eq!(row_status(&task, cx), "Retrying in 12 s (attempt 2) · something odd");
    }

    #[test]
    fn retry_after_counts_down() {
        let mut task = http(1, "a.iso", State::Throttled(503));
        task.rate = Rate(0);
        let cx = Context { now: 1_000, seed_ratio: None };
        assert_eq!(row_status(&task, cx), "Server asked us to slow down (HTTP 503)");
        task.wait_until = Some(1_030);
        assert_eq!(row_status(&task, cx), "Server asked us to wait (HTTP 503) · trying again in 30 s");
        assert_eq!(row(&task, &History::default(), (false, false), cx).short, "Retry in 30 s");
    }

    #[test]
    fn common_failures_are_translated() {
        let refused = Msg::failure_text("tcp connect error: Connection refused (os error 111)");
        assert_eq!(reason(&refused), "The server refused the connection");
        assert_eq!(reason(&haul_ipc::Failure::NotFound.msg()), "Not found on the server (404)");
        assert_eq!(reason(&haul_ipc::Failure::Server(502).msg()), "Server error (HTTP 502)");
        assert_eq!(reason(&Msg::new(DUPLICATE)), "Already downloaded");
        assert_eq!(reason(&Msg::text("odd")), "odd");
    }

    #[test]
    fn help_is_offered_only_for_failures_the_community_can_help_with() {
        let offered =
            |state: State| detail(&http(1, "a.iso", state), &History::default(), Context::default()).ask_help;
        assert!(offered(State::Failed(haul_ipc::Failure::Refused.msg())));
        assert!(offered(State::Failed(Msg::new(CHECKSUM_MISMATCH))));
        // Haul is still trying, or nothing is wrong.
        assert!(!offered(State::Throttled(429)));
        assert!(!offered(State::Paused));
        // The person holds the answer.
        assert!(!offered(State::Failed(Msg::new(LOGIN_NEEDED))));
        assert!(!offered(State::Failed(Msg::new(DUPLICATE))));
        // The site is refusing access, and Haul doesn't get around that.
        assert!(!offered(State::Failed(haul_ipc::Failure::Forbidden.msg())));
        assert!(!offered(State::Failed(Msg::new("ytdlp-sign-in"))));
    }

    #[test]
    fn a_prompt_is_said_once_and_a_still_download_has_no_chart() {
        // The login card says what is needed, so the note above it stays empty.
        let login = detail(
            &http(1, "a.iso", State::Failed(Msg::new(LOGIN_NEEDED))),
            &History::default(),
            Context::default(),
        );
        assert!(login.login && login.note.is_empty() && login.note_title.is_empty() && !login.warn);
        // A plain failure still explains itself, and has no speed to chart.
        let failed = detail(
            &http(1, "a.iso", State::Failed(haul_ipc::Failure::Refused.msg())),
            &History::default(),
            Context::default(),
        );
        assert_eq!(failed.note_title, "What went wrong");
        assert!(failed.warn && !failed.note.is_empty());
        assert!(failed.graph_line.is_empty() && failed.graph_area.is_empty());
    }

    #[test]
    fn login_checksum_and_video() {
        let task = http(1, "a.iso", State::Failed(Msg::new(LOGIN_NEEDED)));
        let d = detail(&task, &History::default(), Context::default());
        assert!(d.login && !d.login_failed && d.can_refresh);
        assert_eq!(d.login_host, "cdn.example.com");
        assert!(row_status(&task, Context::default()).starts_with("Login needed"));

        let mut task = http(1, "a.iso", State::Done);
        task.verified = Some(true);
        let r = row(&task, &History::default(), (false, false), Context::default());
        assert!(r.verified);
        let bad = http(1, "a.iso", State::Failed(Msg::new(CHECKSUM_MISMATCH)));
        assert!(row_status(&bad, Context::default()).starts_with("Checksum mismatch"));

        let video = TaskView { kind: Kind::Video, ..http(1, "talk.mp4", State::Running) };
        let r = row(&video, &History::default(), (false, false), Context::default());
        assert!(r.video);
        assert_eq!(r.size_text, "500 B / ~1 KB");
        assert!(r.can_play, "plays while its segments download");
        let paused = TaskView { kind: Kind::Video, ..http(1, "talk.mp4", State::Paused) };
        assert!(can_play(&paused), "a paused video plays what it saved");
        let empty = TaskView { done: 0, ..paused };
        assert!(!can_play(&empty), "nothing saved yet");
        let queued = TaskView { kind: Kind::Video, ..http(1, "talk.mp4", State::Queued) };
        assert!(!can_play(&queued));
    }

    #[test]
    fn live_streams_record_for_as_long_as_asked() {
        let mut info = haul_ipc::PageInfo {
            live: true,
            stream: Some(StreamFormat::Hls),
            formats: vec![haul_ipc::PageFormat {
                id: "800000".into(),
                height: Some(360),
                video: true,
                audio: true,
                ..haul_ipc::PageFormat::default()
            }],
            ..haul_ipc::PageInfo::default()
        };
        let page = haul_ipc::PageMedia {
            url: "https://live.example.com/a.m3u8".into(),
            result: Some(Ok(info.clone())),
            pick: false,
        };
        let find = page_find(Some(&page));
        assert_eq!((find.state, find.live, find.best.as_str()), (2, true, BEST_VARIANT));
        assert!(find.info.starts_with("Live"), "{}", find.info);
        let ids: Vec<_> = find.formats.iter().map(|f| f.id.to_string()).collect();
        assert_eq!(ids, [BEST_VARIANT, "800000"]);

        let spec = found_media(&info, BEST_VARIANT, 60).unwrap();
        assert_eq!((spec.format, spec.variant, spec.record_secs), (StreamFormat::Hls, None, Some(3600)));
        let spec = found_media(&info, "800000", 0).unwrap();
        assert_eq!((spec.variant, spec.record_secs), (Some(800_000), None));
        // Only a live stream has a length to stop at; a page goes by its yt-dlp format.
        info.live = false;
        assert_eq!(found_media(&info, BEST_VARIANT, 15).unwrap().record_secs, None);
        let page =
            haul_ipc::PageInfo { live: true, best: Some("22".into()), ..haul_ipc::PageInfo::default() };
        let spec = found_media(&page, "22", 15).unwrap();
        assert_eq!(
            (spec.format, spec.format_id.as_deref(), spec.record_secs),
            (StreamFormat::Page, Some("22"), Some(900))
        );
        assert_eq!(found_media(&haul_ipc::PageInfo::default(), "", 0), None);
        // A playlist with one variant still offers it.
        let one = haul_ipc::PageInfo { stream: Some(StreamFormat::Dash), ..haul_ipc::PageInfo::default() };
        let page = haul_ipc::PageMedia {
            url: "https://x.example.com/m.mpd".into(),
            result: Some(Ok(one)),
            pick: false,
        };
        assert_eq!(page_find(Some(&page)).state, 2);
        assert!(page_link("https://live.example.com/news/index.m3u8?token=1").is_some());
    }

    #[test]
    fn a_recording_says_so() {
        let mut task = TaskView { kind: Kind::Video, size: None, ..http(1, "news.mp4", State::Running) };
        task.recording = Some(LiveRecording { secs: 754, limit: Some(3600) });
        let r = row(&task, &History::default(), (false, false), Context::default());
        assert_eq!(r.status, "Recording live · 12:34 of 1:00:00 · 250 B/s");
        assert_eq!(r.short, "Live");
        let d = detail(&task, &History::default(), Context::default());
        assert!(d.badges.iter().any(|b| b.text == "Recording live"));
        let stats: Vec<_> = d.stats.iter().map(|s| (s.label.to_string(), s.value.to_string())).collect();
        assert!(stats.contains(&("Recorded".into(), "12:34".into())), "{stats:?}");
        assert!(stats.contains(&("Time left".into(), "47:26".into())), "{stats:?}");
        task.recording = Some(LiveRecording { secs: 5, limit: None });
        let r = row(&task, &History::default(), (false, false), Context::default());
        assert!(r.status.starts_with("Recording live · 0:05 · "), "{}", r.status);
    }

    #[test]
    fn row_shapes_lanes() {
        let row =
            row(&http(1, "a.iso", State::Running), &History::default(), (false, true), Context::default());
        assert_eq!(row.size_text, "500 B / 1 KB");
        assert_eq!(row.status, "250 B/s · 2 connections · 2 s left");
        let segs: Vec<Seg> = row.segs.iter().collect();
        assert_eq!(segs.len(), 2);
        assert!((segs[1].x - 0.5).abs() < 1e-6 && (segs[1].w - 0.2).abs() < 1e-6);
        assert_eq!(segs[1].conn, 9);
        assert!(segs.iter().all(|s| s.glow));
        assert!(!row.paused && row.can_toggle && row.can_down);
    }

    #[test]
    fn queue_moves_swap_with_queued_neighbours() {
        use haul_ipc::{Command, Position};

        let snap = Snapshot {
            tasks: vec![
                http(1, "a", State::Queued),
                http(2, "b", State::Running),
                http(3, "c", State::Queued),
                http(4, "d", State::Queued),
            ],
            ..Snapshot::default()
        };
        let moved = |ids: &[u64], down| {
            let cmd = move_target(&snap, &ids.iter().copied().map(TaskId).collect::<Vec<_>>(), down)?;
            if let Command::Reorder { ids, to } = cmd { Some((ids, to)) } else { None }
        };
        assert_eq!(moved(&[3], false), Some((vec![TaskId(3)], Position::Before(TaskId(1)))));
        assert_eq!(moved(&[3], true), Some((vec![TaskId(3)], Position::After(TaskId(4)))));
        assert_eq!(moved(&[4, 2, 3], false), Some((vec![TaskId(3), TaskId(4)], Position::Before(TaskId(1)))));
        assert_eq!(moved(&[1], false), None);
        assert_eq!(moved(&[2], true), None);
    }

    #[test]
    fn detail_shows_protocol_and_reported_lane_rates() {
        let mut task = http(1, "a.iso", State::Running);
        task.protocol = Some("HTTP/3".into());
        task.lanes[0].rate = Rate(2_000_000);
        let d = detail(&task, &History::default(), Context::default());
        // The caption says what it is and how it travels; no badge repeats it.
        assert_eq!(d.caption, "Disc image · HTTP/3");
        assert_eq!(d.badges.row_count(), 0);
        assert_eq!(d.lanes.row_data(0).map(|l| l.rate), Some("2.0 MB/s".into()));

        task.state = State::Done;
        task.added_at = 1_000;
        task.finished_at = Some(1_180);
        let now = chrono::Local::now();
        assert!(finished(&task, &now).ends_with("took 3 min"), "{}", finished(&task, &now));
    }

    #[test]
    fn detail_host_and_lanes() {
        let d = detail(&http(1, "a.iso", State::Running), &History::default(), Context::default());
        assert_eq!(d.host, "cdn.example.com");
        assert_eq!(d.lanes.row_count(), 2);
        assert_eq!(d.lanes.row_data(1).map(|l| l.label), Some("#10".into()));
        // A download that isn't moving has no connections to list.
        let d = detail(&http(1, "a.iso", State::Paused), &History::default(), Context::default());
        assert_eq!(d.lanes.row_count(), 0);
        assert!(d.paused);
    }

    #[test]
    fn piece_grid_downsamples() {
        let t = TorrentStats {
            up: Rate(0),
            uploaded: 0,
            seeds: 1,
            peers: 1,
            pieces: vec![0b0000_1111],
            piece_count: 8,
            seeding: false,
            files: Vec::new(),
        };
        assert_eq!(pieces(&t), [1.0, 1.0, 1.0, 1.0, 0.0, 0.0, 0.0, 0.0]);
        let many = TorrentStats { pieces: vec![0xFF; 16], piece_count: 128, ..t };
        assert_eq!(pieces(&many).len(), PIECE_CELLS);
    }

    #[test]
    fn sparkline_path() {
        let (path, x0) = polyline(&[0, 10], 2, 100.0, 20.0).unwrap();
        assert_eq!(path, "M0.0 19.0 L100.0 2.0 ");
        assert!(x0.abs() < f32::EPSILON);
        assert!(polyline(&[0, 0], 2, 100.0, 20.0).is_none());
    }

    fn entry(id: &str, date: Option<&str>, seen: bool) -> PlaylistEntry {
        PlaylistEntry {
            id: id.into(),
            url: format!("https://x/{id}"),
            date: date.map(Into::into),
            seen,
            ..PlaylistEntry::default()
        }
    }

    #[test]
    fn the_playlist_picker_filters_and_chooses() {
        let entries = [
            entry("a", Some("20240101"), true),
            entry("b", Some("20240301"), false),
            entry("c", None, false),
            entry("d", Some("20240601"), false),
        ];
        let mut p = Picker::new("https://x/list", &entries);
        let ids = |v: Vec<PlaylistEntry>| v.into_iter().map(|e| e.id).collect::<Vec<_>>();
        assert_eq!(ids(p.picked(&entries)), ["b", "c", "d"], "new ones, and only new is on");
        p.filter(true, "2024-02-01", "2024-05-31", "");
        assert_eq!(ids(p.picked(&entries)), ["b", "c"], "undated entries pass date filters");
        p.filter(false, "", "", "2");
        assert_eq!(p.shown(&entries).len(), 2);
        p.all(&entries, true);
        assert_eq!(ids(p.picked(&entries)), ["a", "b"]);
        p.toggle(&entries, 0);
        assert_eq!(ids(p.picked(&entries)), ["b"]);
        assert_eq!(p.format(), None);
        p.quality(2);
        assert_eq!(p.format().as_deref(), Some("bv*[height<=720]+ba/b[height<=720]"));
        p.quality(9);
        assert_eq!(p.format().as_deref(), Some("ba/b"));
        let mut find = PageFind::default();
        p.filter(false, "2024-13", "", "");
        p.apply(&mut find, &entries);
        assert_eq!(find.chosen.as_str(), "Dates look like 2024-05-31.");
    }

    #[test]
    fn single_only_playlists_say_why() {
        let playlist = haul_ipc::PlaylistInfo {
            site: "YouTube".into(),
            policy: BulkPolicy::SingleOnly,
            reason: "Its terms forbid it.".into(),
            source: Some("https://www.youtube.com/t/terms".into()),
            ..haul_ipc::PlaylistInfo::default()
        };
        let info = haul_ipc::PageInfo {
            title: Some("A channel".into()),
            playlist: Some(playlist),
            ..haul_ipc::PageInfo::default()
        };
        let page = haul_ipc::PageMedia {
            url: "https://www.youtube.com/@x".into(),
            result: Some(Ok(info)),
            pick: false,
        };
        let find = page_find(Some(&page));
        assert!(find.playlist && !find.bulk && find.state == 2);
        assert!(find.policy_note.contains("YouTube") && find.policy_note.contains("Its terms forbid it."));
        assert_eq!(find.policy_source.as_str(), "https://www.youtube.com/t/terms");
    }

    #[test]
    fn unpacking_shows_on_the_row_and_in_the_details() {
        let mut task = TaskView { state: State::Done, name: Some("a.zip".into()), ..TaskView::default() };
        let view = |state| Some(haul_ipc::UnpackView::new(state, "/d/a.zip".into()));
        task.unpack = view(UnpackState::Running);
        assert_eq!(unpack_status(&task).unwrap().1, "Unpacking");
        task.unpack = view(UnpackState::Offered);
        assert_eq!(unpack_status(&task), None);

        let mut totals = haul_ipc::Totals::default();
        let detail = |task: &TaskView, totals: &haul_ipc::Totals| {
            let mut d = Detail::default();
            unpack(task, totals, &mut d);
            d
        };
        assert_eq!(detail(&task, &totals).unpack, 9, "no baler: the suggestion");
        totals.settings.unpack.suggest_baler = false;
        assert_eq!(detail(&task, &totals).unpack, 0, "dismissed");
        totals.baler.gui = true;
        assert_eq!(detail(&task, &totals).unpack, 10, "only baler's window");
        totals.baler.cli = true;
        let d = detail(&task, &totals);
        assert!(d.unpack == 1 && d.can_open_baler);
        task.unpack = view(UnpackState::Done {
            into: Some("/d/a".into()),
            trashed: true,
            partly: false,
            seeding: false,
            trash_later: false,
        });
        let d = detail(&task, &totals);
        assert_eq!((d.unpack, d.unpack_into.as_str()), (7, "/d/a"));
        assert!(d.unpack_text.contains("Trash"));
        task.unpack = view(UnpackState::WaitingForParts(2));
        assert!(detail(&task, &totals).unpack_text.contains("2 more parts"));
        task.state = State::Running;
        assert_eq!(detail(&task, &totals).unpack, 0, "only finished files");

        // A torrent with three archives.
        task.state = State::Done;
        let torrent = |state, unpacked: u32, more: usize| {
            let more = (0..more).map(|i| format!("/d/t/{i}.zip").into()).collect();
            Some(haul_ipc::UnpackView {
                more,
                unpacked,
                ..haul_ipc::UnpackView::new(state, "/d/t/a.zip".into())
            })
        };
        task.unpack = torrent(UnpackState::Offered, 0, 2);
        assert!(detail(&task, &totals).unpack_text.contains("3 archives"));
        task.unpack = torrent(UnpackState::Running, 1, 1);
        assert!(detail(&task, &totals).unpack_text.contains("archive 2 of 3"));
        totals.settings.unpack.trash_archive = true;
        let done = |trash_later| UnpackState::Done {
            into: Some("/d/t".into()),
            trashed: false,
            partly: false,
            seeding: true,
            trash_later,
        };
        task.unpack = torrent(done(false), 2, 0);
        let text = detail(&task, &totals).unpack_text;
        assert!(text.contains("3 archives in t") && text.contains("while the torrent seeds."), "{text}");
        task.unpack = torrent(done(true), 2, 0);
        let text = detail(&task, &totals).unpack_text;
        assert!(text.contains("while the torrent seeds, then go to the Trash"), "{text}");
    }

    #[test]
    fn playlists_show_as_groups() {
        let group = haul_ipc::TaskGroup { id: 7, title: "Talks".into() };
        let snap = Snapshot {
            tasks: vec![
                TaskView { id: TaskId(1), group: Some(group.clone()), ..TaskView::default() },
                TaskView { id: TaskId(2), ..TaskView::default() },
            ],
            ..Snapshot::default()
        };
        assert_eq!(tag(&snap.tasks[0]), "▤ Talks");
        let f = Filter::from_key("group:7");
        assert_eq!(f, Filter::Group(7));
        assert_eq!(visible(&snap, f, None, "", &Seen::default()).len(), 1);
        let follows = library::follows(&snap, &Seen::default());
        let item = follows.iter().find(|n| n.key == "group:7").unwrap();
        assert_eq!((item.title.as_str(), item.letter.as_str()), ("Talks", "T"));
    }

    #[test]
    fn watched_playlists_stay_in_the_sidebar_and_say_how_they_went() {
        let watched = haul_ipc::WatchedPlaylist {
            group: 9,
            title: "Feed".into(),
            watch: Some(haul_ipc::Watch { every: 7 * haul_ipc::WATCH_DAILY, max: Some(3) }),
            checked: Some(1_000),
            runs: 2,
            found: 2,
            ..haul_ipc::WatchedPlaylist::default()
        };
        let mut snap = Snapshot::default();
        snap.totals.playlists = vec![watched];
        let follows = library::follows(&snap, &Seen::default());
        let item = follows.iter().find(|n| n.key == "group:9").expect("listed without videos");
        assert_eq!((item.title.as_str(), item.count), ("Feed", 0));
        let now = chrono::DateTime::from_timestamp(2_000, 0).unwrap();
        let shown = library::follow_head(&snap, 9, &now);
        assert!(shown.on);
        assert_eq!(shown.every, 2);
        assert!(shown.note.contains("2 new videos added"), "{}", shown.note);
        assert_eq!(shown.pending, 0);
        snap.totals.playlists[0].pending = 12;
        let waiting = library::follow_head(&snap, 9, &now);
        assert!(waiting.note.ends_with("2 new videos added · 12 more waiting"), "{}", waiting.note);
        assert_eq!(waiting.pending, 12);
        snap.totals.playlists[0].watch = None;
        assert_eq!(library::follow_head(&snap, 9, &now).pending, 0, "only while watched");
        snap.totals.playlists[0].watch = Some(haul_ipc::Watch::default());
        snap.totals.playlists[0].pending = 0;
        snap.totals.playlists[0].error = Some(haul_ipc::Msg::text("yt-dlp failed"));
        assert_eq!(library::follow_head(&snap, 9, &now).note, "Couldn't check it: yt-dlp failed");
    }

    #[test]
    fn the_picker_watches_with_its_most() {
        let entries = [PlaylistEntry { id: "a".into(), ..PlaylistEntry::default() }];
        let mut picker = Picker::new("https://x.example/list", &entries);
        assert_eq!(picker.watch(), None);
        picker.filter(false, "", "", "5");
        picker.set_watch(true, 0);
        assert_eq!(picker.watch(), Some(haul_ipc::Watch { every: 6 * 3600, max: Some(5) }));
        picker.set_watch(true, 9);
        assert_eq!(picker.watch().map(|w| w.every), Some(7 * haul_ipc::WATCH_DAILY));
        assert_eq!((watch_every(1), every_choice(haul_ipc::WATCH_DAILY), every_choice(60)), (86_400, 1, 0));
    }
}
