//! The library-first views: finished items by day, what's still saving grouped by what it
//! needs, followed playlists, the tools Haul works with, and the card a pasted link gets.

use std::{collections::BTreeSet, fmt::Write as _};

use chrono::{DateTime, TimeZone};
use haul_ipc::{DUPLICATE, Kind, Snapshot, State, TaskView, Via, WatchedPlaylist, YtdlpSource, YtdlpStatus};
use haul_ui_markup::main::{
    FollowHead, FollowItem, LibItem, NavItem, SaveCard, SaveItem, SavingStrip, Stat, Tone, ToolCard,
};
use slint::{ModelRc, SharedString, VecModel};

use super::{
    category::Category,
    format,
    view::{self, Filter},
};
use crate::i18n::{tr, trn};

/// Failures a fresh link can fix: the server no longer serves this one to us.
const LINK_FAILURES: [&str; 5] =
    ["download-not-found", "download-forbidden", "download-gone", "download-http-status", "download-changed"];

/// Which finished items are new: those finished after `before`, except the ones looked at since.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Seen {
    pub before: u64,
    pub ids: BTreeSet<u64>,
    /// Looked at in New during this visit: still listed there until the view changes. Not saved.
    pub kept: BTreeSet<u64>,
}

impl Seen {
    pub(super) fn fresh(&self, task: &TaskView) -> bool {
        task.state == State::Done
            && task.finished_at.unwrap_or(task.added_at) > self.before
            && !self.ids.contains(&task.id.0)
    }

    /// Listed under New: not looked at yet, or looked at during this visit.
    pub(super) fn in_new(&self, task: &TaskView) -> bool {
        self.fresh(task) || self.kept.contains(&task.id.0)
    }

    /// Looked at, as of `snap`; returns whether that changed what's saved. Ids of tasks that
    /// are gone are forgotten here, where `snap` is a real one.
    pub(super) fn look(&mut self, task: &TaskView, snap: &Snapshot) -> bool {
        if !self.fresh(task) {
            return false;
        }
        self.kept.insert(task.id.0);
        self.ids.retain(|id| snap.tasks.iter().any(|t| t.id.0 == *id && t.state == State::Done));
        self.ids.insert(task.id.0)
    }

    /// Everything up to now is seen.
    pub(super) fn all(&mut self, now: u64) {
        self.before = now;
        self.ids.clear();
        self.kept.clear();
    }
}

/// The kind of file, for tiles and icons: 0 video, 1 audio, 2 image, 3 archive, 4 document,
/// 5 program, 6 disc image, 7 a torrent's folder, 8 other.
pub(super) fn kind_of(task: &TaskView) -> i32 {
    let name = task.display_name();
    if task.kind == Kind::Video {
        return 0;
    }
    kind_of_name(name, task.kind == Kind::Torrent)
}

pub(super) fn kind_of_name(name: &str, torrent: bool) -> i32 {
    let lower = name.to_ascii_lowercase();
    let ext = lower.rsplit_once('.').map_or("", |(_, e)| e);
    if matches!(
        ext,
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "avif" | "heic" | "svg" | "bmp" | "tif" | "tiff"
    ) {
        return 2;
    }
    if matches!(ext, "iso" | "img" | "dmg") {
        return 6;
    }
    match Category::of(name) {
        Category::Video => 0,
        Category::Audio => 1,
        Category::Archives => 3,
        Category::Documents => 4,
        Category::Programs => 5,
        Category::Other if torrent && ext_of(name).is_empty() => 7,
        Category::Other => 8,
    }
}

/// "TAR.XZ", "ISO": the extension shown on a tile; empty when the name has none.
pub(super) fn ext_of(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    for double in [".tar.gz", ".tar.xz", ".tar.zst", ".tar.bz2", ".tar.lz"] {
        if lower.ends_with(double) {
            return double.trim_start_matches('.').to_ascii_uppercase();
        }
    }
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && (1..=5).contains(&ext.len()) => ext.to_ascii_uppercase(),
        _ => String::new(),
    }
}

/// Where a task came from, for a card: the playlist, the site of the page it was found on, the
/// torrent, or the site it was fetched from.
fn source(task: &TaskView) -> String {
    if let Some(g) = &task.group {
        return g.title.clone();
    }
    if let Some(page) = &task.origin.page {
        return host(page);
    }
    if task.kind == Kind::Torrent {
        return tr!("Torrent");
    }
    host(&task.url)
}

/// The host part of a link, without user info.
pub(super) fn host(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    authority.rsplit('@').next().unwrap_or(authority).to_owned()
}

/// "34 min ago", "3 h ago", "yesterday", "Mon", "30 Nov".
pub(super) fn ago<Tz: TimeZone>(now: &DateTime<Tz>, at: u64) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let secs = crate::clock::unix(now).saturating_sub(at);
    if secs < 60 {
        return tr!("just now");
    }
    if secs < 3600 {
        return tr!("{} min ago", secs / 60);
    }
    match day_index(now, at) {
        0 => tr!("{} h ago", secs / 3600),
        1 => tr!("yesterday"),
        _ => crate::clock::describe(now, at)
            .rsplit_once(' ')
            .map_or_else(String::new, |(day, _)| day.to_owned()),
    }
}

/// Days between `at` and today, in local time: 0 today, 1 yesterday.
fn day_index<Tz: TimeZone>(now: &DateTime<Tz>, at: u64) -> i64 {
    let Ok(at) = i64::try_from(at) else { return 0 };
    let Some(then) = now.timezone().timestamp_opt(at, 0).single() else { return 0 };
    (now.date_naive() - then.date_naive()).num_days()
}

/// One finished (or still saving) task as a library item.
pub(super) fn item<Tz: TimeZone>(task: &TaskView, now: &DateTime<Tz>, seen: &Seen) -> LibItem
where
    Tz::Offset: std::fmt::Display,
{
    let at = task.finished_at.unwrap_or(task.added_at);
    let name = task.display_name();
    let saving = task.state != State::Done;
    LibItem {
        id: view::id_key(task.id),
        title: name.into(),
        source: source(task).into(),
        when: if saving { tr!("saving") } else { ago(now, at) }.into(),
        size: task.size.map_or_default(format::bytes).into(),
        kind: kind_of(task),
        ext: ext_of(name).into(),
        verified: task.verified == Some(true),
        fresh: seen.fresh(task),
        has_folder: task.path.is_some(),
        can_play: false,
        saving,
        fraction: task.fraction().unwrap_or(0.0),
        // Set by the window, which has the thumbnails.
        thumb: slint::Image::default(),
        marked: false,
    }
}

/// A library section before it's handed to the window.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Section {
    pub title: String,
    pub note: String,
    /// Every item is new, so the note says it once and the items show no dots.
    pub all_fresh: bool,
    pub items: Vec<LibItem>,
}

/// Finished tasks newest first, in Today, Yesterday, This week and Earlier.
pub(super) fn sections<Tz: TimeZone>(tasks: &[&TaskView], now: &DateTime<Tz>, seen: &Seen) -> Vec<Section>
where
    Tz::Offset: std::fmt::Display,
{
    let mut done: Vec<&TaskView> = tasks.iter().copied().filter(|t| t.state == State::Done).collect();
    done.sort_by_key(|t| std::cmp::Reverse(t.finished_at.unwrap_or(t.added_at)));
    let titles = [tr!("Today"), tr!("Yesterday"), tr!("This week"), tr!("Earlier")];
    let mut buckets: [Vec<&TaskView>; 4] = Default::default();
    for t in done {
        let bucket = match day_index(now, t.finished_at.unwrap_or(t.added_at)) {
            ..=0 => 0,
            1 => 1,
            2..7 => 2,
            _ => 3,
        };
        buckets[bucket].push(t);
    }
    titles
        .into_iter()
        .zip(buckets)
        .filter(|(_, b)| !b.is_empty())
        .map(|(title, b)| {
            // New is said once: here when the whole group is, otherwise by each new item's dot.
            let all_fresh = b.len() > 1 && b.iter().all(|t| seen.fresh(t));
            let size: u64 = b.iter().filter_map(|t| t.size).sum();
            let note = if all_fresh {
                format!("{} · {}", tr!("All new"), format::bytes(size))
            } else {
                format::bytes(size)
            };
            Section { title, note, all_fresh, items: b.iter().map(|t| item(t, now, seen)).collect() }
        })
        .collect()
}

/// A followed playlist's page: what's saving now, then what it saved by day.
pub(super) fn group_sections<Tz: TimeZone>(
    tasks: &[&TaskView],
    now: &DateTime<Tz>,
    seen: &Seen,
) -> Vec<Section>
where
    Tz::Offset: std::fmt::Display,
{
    let saving: Vec<LibItem> =
        tasks.iter().filter(|t| t.state != State::Done).map(|t| item(t, now, seen)).collect();
    let mut out = Vec::new();
    if !saving.is_empty() {
        out.push(Section { title: tr!("Saving now"), note: String::new(), all_fresh: false, items: saving });
    }
    out.extend(sections(tasks, now, seen));
    out
}

/// "All 32", then each kind of file the library has.
pub(super) fn chips(snap: &Snapshot, current: Option<Category>) -> Vec<NavItem> {
    let done: Vec<&TaskView> = snap.tasks.iter().filter(|t| t.state == State::Done).collect();
    let mut out = vec![nav("all", &tr!("All"), done.len())];
    for c in Category::ALL {
        let n = done.iter().filter(|t| Category::of(t.display_name()) == c).count();
        if n > 0 || current == Some(c) {
            out.push(nav(c.key(), &c.label(), n));
        }
    }
    out
}

fn nav(key: &str, label: &str, count: usize) -> NavItem {
    NavItem { key: key.into(), label: label.into(), count: clamp(count), tone: Tone::Normal }
}

fn clamp(n: usize) -> i32 {
    i32::try_from(n).unwrap_or(i32::MAX)
}

/// Not finished, or finished and still sharing: what the Saving view lists.
pub(super) fn in_saving(task: &TaskView) -> bool {
    task.state != State::Done || task.seed_retry.is_some() || task.torrent.as_ref().is_some_and(|t| t.seeding)
}

/// Failed, so something is asked of the user.
pub(super) fn needs_you(task: &TaskView) -> bool {
    matches!(task.state, State::Failed(_))
}

/// The groups of the Saving view, in order: title, which tasks, tone.
fn group_of(task: &TaskView) -> usize {
    match &task.state {
        State::Failed(_) => 0,
        State::Running | State::Probing | State::Throttled(_) => 1,
        State::Queued if task.retry.is_some() => 1,
        State::Queued => 2,
        State::Paused => 3,
        State::Done => 4,
    }
}

/// The Saving view's lines: each group's header followed by its rows.
pub(super) fn save_items(
    tasks: &[&TaskView],
    rows: impl Fn(&TaskView) -> haul_ui_markup::main::RowData,
) -> Vec<SaveItem> {
    let titles = [tr!("Needs you"), tr!("Saving"), tr!("Up next"), tr!("Paused"), tr!("Sharing back")];
    let mut groups: [Vec<&TaskView>; 5] = Default::default();
    for t in tasks.iter().copied().filter(|t| in_saving(t)) {
        groups[group_of(t)].push(t);
    }
    let mut out = Vec::new();
    for (i, (title, tasks)) in titles.into_iter().zip(groups).enumerate() {
        if tasks.is_empty() {
            continue;
        }
        let note = if i == 4 { tr!("Uploading to others until the ratio is met") } else { String::new() };
        out.push(SaveItem {
            header: true,
            marked: false,
            title: title.into(),
            count: clamp(tasks.len()),
            note: note.into(),
            tone: if i == 0 { Tone::Warn } else { Tone::Normal },
            row: haul_ui_markup::main::RowData::default(),
        });
        out.extend(tasks.into_iter().map(|t| SaveItem {
            header: false,
            row: rows(t),
            ..SaveItem::default()
        }));
    }
    out
}

/// "6 saving · all done in about 8 min". What needs the user has its own group right below.
pub(super) fn summary(snap: &Snapshot) -> String {
    let live = snap.tasks.iter().filter(|t| matches!(t.state, State::Running | State::Probing)).count();
    let left: u64 = snap
        .tasks
        .iter()
        .filter(|t| matches!(t.state, State::Running | State::Probing | State::Throttled(_) | State::Queued))
        .filter_map(|t| t.size.map(|s| s.saturating_sub(t.done)))
        .sum();
    let mut parts = Vec::new();
    if live > 0 {
        parts.push(trn!("{n} saving", "{n} saving", live));
        if let Some(eta) = format::eta(left, snap.totals.down.0) {
            parts.push(tr!("all done in about {}", eta));
        }
    } else {
        parts.push(tr!("Nothing moving right now"));
    }
    parts.join(" · ")
}

/// The Library heading's link to Saving: how many are still saving, and how many of those need the user.
/// `None` when nothing is.
pub(super) fn strip(snap: &Snapshot) -> Option<SavingStrip> {
    let saving: Vec<&TaskView> = snap.tasks.iter().filter(|t| t.state != State::Done).collect();
    let needs = saving.iter().filter(|t| needs_you(t)).count();
    (!saving.is_empty()).then(|| SavingStrip { count: clamp(saving.len()), needs: clamp(needs) })
}

/// A letter for a title's avatar.
fn letter(title: &str) -> String {
    title.chars().find(|c| c.is_alphanumeric()).map_or_else(|| "·".to_owned(), |c| c.to_uppercase().collect())
}

fn hue(group: u64) -> i32 {
    i32::try_from(group % 8).unwrap_or_default()
}

/// Watched playlists and playlists with downloads, for the sidebar.
pub(super) fn follows(snap: &Snapshot, seen: &Seen) -> Vec<FollowItem> {
    let mut out: Vec<FollowItem> = Vec::new();
    let watched = snap.totals.playlists.iter().map(|p| (p.group, p.title.as_str()));
    let groups = snap.tasks.iter().filter_map(|t| t.group.as_ref()).map(|g| (g.id, g.title.as_str()));
    for (id, title) in watched.chain(groups) {
        if out.iter().any(|f| f.key == Filter::Group(id).key()) {
            continue;
        }
        let p = snap.totals.playlists.iter().find(|p| p.group == id);
        let fresh = snap
            .tasks
            .iter()
            .filter(|t| t.group.as_ref().is_some_and(|g| g.id == id) && seen.fresh(t))
            .count();
        out.push(FollowItem {
            key: Filter::Group(id).key().into(),
            title: title.into(),
            letter: letter(title).into(),
            hue: hue(id),
            count: clamp(fresh),
            checking: p.is_some_and(|p| p.checking),
            failed: p.is_some_and(|p| p.error.is_some()),
        });
    }
    out
}

/// A followed playlist's header: what it is, what it saved, when it's checked.
pub(super) fn follow_head<Tz: TimeZone>(snap: &Snapshot, id: u64, now: &DateTime<Tz>) -> FollowHead
where
    Tz::Offset: std::fmt::Display,
{
    let tasks: Vec<&TaskView> =
        snap.tasks.iter().filter(|t| t.group.as_ref().is_some_and(|g| g.id == id)).collect();
    let title = snap
        .totals
        .playlists
        .iter()
        .find(|p| p.group == id)
        .map(|p| p.title.clone())
        .or_else(|| tasks.iter().find_map(|t| t.group.as_ref().map(|g| g.title.clone())))
        .unwrap_or_default();
    let p = snap.totals.playlists.iter().find(|p| p.group == id);
    let saved = tasks.iter().filter(|t| t.state == State::Done).count();
    let size: u64 = tasks.iter().filter(|t| t.state == State::Done).filter_map(|t| t.size).sum();
    let mut stats = vec![trn!("{n} saved", "{n} saved", saved), format::bytes(size)];
    if let Some(p) = p {
        if let Some(at) = p.checked {
            stats.push(tr!("Checked {}", ago(now, at)));
        }
        if let (Some(w), Some(at)) = (p.watch, p.checked) {
            let next = (at + w.every).saturating_sub(crate::clock::unix(now));
            stats.push(tr!("Next check in {}", rough(next)));
        }
    }
    let (note, failed) = p.map_or_default(|p| note(p, now));
    FollowHead {
        key: Filter::Group(id).key().into(),
        title: title.as_str().into(),
        url: p.map_or_default(|p| p.url.clone()).into(),
        letter: letter(&title).into(),
        hue: hue(id),
        stats: stats.join("  ·  ").into(),
        on: p.is_some_and(|p| p.watch.is_some()),
        every: p.and_then(|p| p.watch).map_or(1, |w| view::every_choice(w.every)),
        checking: p.is_some_and(|p| p.checking),
        note: note.into(),
        failed,
        pending: p.filter(|p| p.watch.is_some()).map_or(0, |p| i32::try_from(p.pending).unwrap_or(i32::MAX)),
    }
}

/// "22 h", "40 min": a wait, without false precision.
fn rough(secs: u64) -> String {
    match secs {
        0..3600 => format::duration(secs.max(60)),
        _ => tr!("{} h", (secs + 1800) / 3600),
    }
}

/// What the last check found, or why it couldn't run.
fn note<Tz: TimeZone>(p: &WatchedPlaylist, now: &DateTime<Tz>) -> (String, bool)
where
    Tz::Offset: std::fmt::Display,
{
    if let Some(e) = &p.error {
        return (tr!("Couldn't check it: {}", crate::i18n::msg(e)), true);
    }
    let found = match (p.checked.filter(|_| p.runs > 0), p.checking) {
        (_, true) => String::new(),
        (Some(at), false) => match p.found {
            0 => tr!("Checked {} · nothing new", crate::clock::describe(now, at)),
            n => trn!(
                "Checked {} · {n} new video added",
                "Checked {} · {n} new videos added",
                n,
                crate::clock::describe(now, at)
            ),
        },
        (None, false) if p.watch.is_some() => {
            tr!("Checked from time to time, gently; new videos are added like the first ones.")
        }
        (None, false) => tr!("Not checked for new videos. Turn checks on to keep it up to date."),
    };
    let waiting = p.watch.is_some() && p.pending > 0;
    let note = match p.pending {
        n if waiting && found.is_empty() => trn!("{n} more waiting", "{n} more waiting", n),
        n if waiting => format!("{found} · {}", trn!("{n} more waiting", "{n} more waiting", n)),
        _ => found,
    };
    (note, false)
}

/// The inspector's progress and file facts.
pub(super) fn fill(d: &mut haul_ui_markup::main::Detail, task: &TaskView) {
    let live = matches!(task.state, State::Running | State::Probing | State::Throttled(_));
    d.caption = caption(task).into();
    d.kind = kind_of(task);
    d.ext = ext_of(task.display_name()).into();
    d.done = task.state == State::Done && !in_saving(task);
    d.percent = task
        .fraction()
        .filter(|_| task.state != State::Done)
        .map_or_default(|f| format::fixed(f64::from(f) * 100.0, 0))
        .into();
    d.of_text = match task.size {
        Some(_) => tr!("{} of {}", format::bytes(task.done), view::total(task)),
        None => format::bytes(task.done),
    }
    .into();
    d.rate = if live { format::rate(task.rate.0) } else { String::new() }.into();
    d.left = task
        .size
        .and_then(|s| format::eta(s.saturating_sub(task.done), task.rate.0))
        .filter(|_| live)
        .map_or_default(|e| tr!("{} left", e))
        .into();
    d.file_info = model(if task.state == State::Done { file_info(task) } else { Vec::new() });
}

/// "Where it came from" for a finished task.
pub(super) fn origin<Tz: TimeZone>(task: &TaskView, now: &DateTime<Tz>) -> Vec<Stat>
where
    Tz::Offset: std::fmt::Display,
{
    let origin = &task.origin;
    let mut out = Vec::new();
    // A video yt-dlp fetched has the page as its link.
    let page = origin.page.as_ref().or_else(|| origin.tool.as_ref().map(|_| &task.url));
    if let Some(page) = page {
        out.push(pair(&tr!("Page"), page.clone()));
    }
    // A torrent's link is its name, which is the title above.
    if task.kind != Kind::Torrent && origin.tool.is_none() {
        out.push(pair(&tr!("Link"), task.url.clone()));
    }
    if let Some(g) = &task.group {
        out.push(pair(&tr!("Playlist"), g.title.clone()));
    }
    if let Some(via) = origin.via {
        out.push(pair(&tr!("Sent from"), via_text(via)));
    }
    if task.added_at > 0 {
        out.push(pair(&tr!("Added"), crate::clock::describe(now, task.added_at)));
    }
    if let Some(at) = task.finished_at {
        out.push(pair(&tr!("Saved"), crate::clock::describe(now, at)));
    }
    // Only another program is worth naming; Haul's own way is in the caption.
    if let Some(tool) = &origin.tool {
        out.push(pair(&tr!("Saved with"), tool.clone()));
    }
    out
}

fn via_text(via: Via) -> String {
    match via {
        Via::Browser => tr!("Your browser"),
        Via::Cli => tr!("The command line"),
        Via::Rpc => tr!("Remote control"),
        Via::Import => tr!("An imported list"),
    }
}

/// "File" for a finished task: size, folder, checksum and how long it took.
pub(super) fn file_info(task: &TaskView) -> Vec<Stat> {
    let mut out = Vec::new();
    if let Some(size) = task.size {
        out.push(pair(&tr!("Size"), format::bytes(size)));
    }
    if let Some(path) = &task.path {
        out.push(pair(&tr!("Saved to"), path.display().to_string()));
    }
    out.push(pair(
        &tr!("Checksum"),
        match task.verified {
            Some(true) => tr!("Matched the one it was added with"),
            Some(false) => tr!("Didn't match"),
            None => tr!("None given"),
        },
    ));
    if let Some(sha256) = &task.origin.sha256 {
        out.push(Stat { copy_label: tr!("Copy SHA-256").into(), ..pair("SHA-256", sha256.clone()) });
    }
    if let Some(took) =
        task.finished_at.and_then(|f| f.checked_sub(task.added_at)).filter(|_| task.added_at > 0)
    {
        out.push(pair(&tr!("Took"), format::duration(took.max(1))));
    }
    out
}

fn pair(label: &str, value: String) -> Stat {
    Stat { label: label.into(), value: value.into(), ..Stat::default() }
}

/// "Archive · HTTP/2": the inspector's caption, the one place that says what it is and how it travels.
pub(super) fn caption(task: &TaskView) -> String {
    let kind = match kind_of(task) {
        0 => tr!("Video"),
        1 => tr!("Audio"),
        2 => tr!("Image"),
        3 => tr!("Archive"),
        4 => tr!("Document"),
        5 => tr!("Program"),
        6 => tr!("Disc image"),
        7 => tr!("Folder"),
        _ => tr!("File"),
    };
    let how = match task.kind {
        Kind::Torrent => tr!("Torrent"),
        Kind::Video => tr!("Stream"),
        Kind::Http => task.protocol.clone().unwrap_or_else(|| "HTTP".to_owned()),
    };
    format!("{kind} · {how}")
}

/// What a link typed or pasted in the search field becomes.
pub(super) fn save_card(text: &str, snap: &Snapshot) -> SaveCard {
    let links = view::links(text);
    let Some(first) = links.first() else { return SaveCard::default() };
    let folder = folder_name(&snap.totals.settings.download_dir);
    if links.len() > 1 {
        return SaveCard {
            shown: true,
            many: true,
            kind_text: trn!("{n} link", "{n} links", links.len()).into(),
            title: super::link_name(first).into(),
            meta: host(first).into(),
            kind: 8,
            chips: strings(&[tr!("Haul"), folder]),
            ..SaveCard::default()
        };
    }
    let lower = first.to_ascii_lowercase();
    if lower.starts_with("magnet:") || lower.ends_with(".torrent") {
        return SaveCard {
            shown: true,
            kind_text: tr!("Torrent · Magnet link").into(),
            title: super::link_name(first).into(),
            meta: SharedString::new(),
            kind: 7,
            chips: strings(&[tr!("BitTorrent"), folder]),
            ..SaveCard::default()
        };
    }
    if haul_zynk::resolve_share_url(first).is_some() {
        return SaveCard {
            shown: true,
            kind_text: tr!("Zynk link").into(),
            title: tr!("Shared with Zynk").into(),
            meta: host(first).into(),
            kind: 8,
            chips: strings(&[tr!("Haul"), tr!("Resumable"), folder]),
            ..SaveCard::default()
        };
    }
    let path = lower.split(['?', '#']).next().unwrap_or(&lower);
    let stream = match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some("m3u8") => Some("HLS"),
        Some("mpd") => Some("DASH"),
        _ => None,
    };
    if let Some(what) = stream {
        return SaveCard {
            shown: true,
            kind_text: format!("{} · {what}", tr!("Stream")).into(),
            title: super::link_name(first).into(),
            meta: host(first).into(),
            kind: 0,
            chips: strings(&[tr!("Haul"), tr!("Joined with ffmpeg"), folder]),
            ..SaveCard::default()
        };
    }
    if view::page_link(first).is_some() {
        let ready = snap.totals.ytdlp.active.is_some();
        return SaveCard {
            shown: true,
            kind_text: format!("{} · yt-dlp", tr!("Web page")).into(),
            title: host(first).into(),
            meta: first.as_str().into(),
            kind: 8,
            chips: strings(&[tr!("yt-dlp"), tr!("One item"), folder]),
            note: if ready {
                SharedString::new()
            } else {
                tr!("yt-dlp isn't on yet. Turn it on under Tools to save video from web pages.").into()
            },
            page: true,
            many: false,
        };
    }
    let name = super::link_name(first);
    let kind = kind_of_name(&name, false);
    SaveCard {
        shown: true,
        kind_text: format!(
            "{} · {}",
            kind_label(kind),
            if lower.starts_with("https") { "HTTPS" } else { "HTTP" }
        )
        .into(),
        title: name.into(),
        meta: host(first).into(),
        kind,
        chips: strings(&[tr!("Haul"), tr!("Lanes"), folder]),
        ..SaveCard::default()
    }
}

fn kind_label(kind: i32) -> String {
    match kind {
        0 => tr!("Video"),
        1 => tr!("Audio"),
        2 => tr!("Image"),
        3 => tr!("Archive"),
        4 => tr!("Document"),
        5 => tr!("Program"),
        6 => tr!("Disc image"),
        _ => tr!("File"),
    }
}

fn folder_name(dir: &std::path::Path) -> String {
    let shown = dir.display().to_string();
    match std::env::var_os("HOME").map(std::path::PathBuf::from) {
        Some(home) if dir.starts_with(&home) => {
            format!("~/{}", dir.strip_prefix(&home).map_or_default(|p| p.display().to_string()))
        }
        _ => shown,
    }
}

fn strings(items: &[String]) -> ModelRc<SharedString> {
    model(items.iter().filter(|s| !s.is_empty()).map(|s| SharedString::from(s.as_str())).collect())
}

/// Media tools are on: some yt-dlp is there to use.
pub(super) fn tools_on(y: &YtdlpStatus) -> bool {
    y.active.is_some()
}

/// What the sidebar's Tools row warns about: why the media tools failed, or nothing.
pub(super) fn tools_trouble(y: &YtdlpStatus) -> String {
    y.error.as_ref().map_or_else(String::new, crate::i18n::msg)
}

/// yt-dlp's card on the Tools page.
pub(super) fn media_tools(y: &YtdlpStatus) -> Vec<ToolCard> {
    let source = match y.active.as_ref().map(|c| c.source) {
        Some(YtdlpSource::Managed) => tr!("Official release, checksum checked"),
        Some(YtdlpSource::Configured) => tr!("Your own copy, from Haul's settings"),
        Some(YtdlpSource::System) => tr!("Found on your system"),
        None => tr!("Not installed"),
    };
    let status = if let Some(e) = &y.error {
        tr!("Couldn't get yt-dlp: {}", crate::i18n::msg(e))
    } else if y.job.is_some() {
        view::ytdlp_job(y)
    } else if y.managed.is_some() {
        tr!("Haul updates it once a day")
    } else if y.active.is_some() {
        tr!("Haul uses this copy as it is")
    } else {
        tr!("Off until you turn it on")
    };
    let managed = y.managed.is_some();
    let (act, act_label) = match (managed, y.active.is_some()) {
        (true, _) => ("install", tr!("Update")),
        (false, true) => ("install", tr!("Use Haul's own copy")),
        (false, false) => ("install", tr!("Turn on")),
    };
    vec![ToolCard {
        key: "ytdlp".into(),
        name: "yt-dlp".into(),
        version: y.active.as_ref().and_then(|c| c.version.clone()).unwrap_or_default().into(),
        about: tr!("Video and audio from web pages, one item at a time").into(),
        source: source.into(),
        ok: y.active.is_some(),
        status: status.into(),
        warn: y.error.is_some(),
        busy: y.job.is_some(),
        act: act.into(),
        act_label: act_label.into(),
        act2: if managed { "remove" } else { "" }.into(),
        act2_label: if managed { tr!("Remove") } else { String::new() }.into(),
    }]
}

/// The button a row shows when it needs the user, and what it does.
pub(super) fn need(task: &TaskView) -> (String, &'static str) {
    if task.state.needs_login() {
        return (tr!("Log in…"), "login");
    }
    if task.state.needs_passphrase() {
        return (tr!("Unlock…"), "passphrase");
    }
    if task.state.failed_with(DUPLICATE) {
        return (tr!("Download anyway…"), "allow");
    }
    match &task.state {
        State::Failed(why) if task.kind == Kind::Http && LINK_FAILURES.contains(&why.id.as_str()) => {
            (tr!("Get a fresh link…"), "refresh")
        }
        State::Failed(_) => (tr!("Try again"), "resume"),
        _ => (String::new(), ""),
    }
}

/// "media.example.org · 517 MB of 812 MB · 63%": a row's quiet line.
pub(super) fn sub(task: &TaskView) -> String {
    let mut parts = vec![source(task)];
    match (task.size, task.state == State::Done) {
        (Some(size), true) => parts.push(format::bytes(size)),
        (Some(size), false) => {
            parts.push(tr!("{} of {}", format::bytes(task.done), format::bytes(size)));
            if let Some(f) = task.fraction() {
                parts.push(format::percent(f));
            }
        }
        (None, _) if task.done > 0 => parts.push(format::bytes(task.done)),
        (None, _) => {}
    }
    match &task.state {
        State::Queued if task.retry.is_none() => parts.push(tr!("Up next")),
        State::Paused => parts.push(tr!("Paused")),
        _ => {}
    }
    parts.join(" · ")
}

/// Total speed over the last minute as path commands in a 300 x 40 box.
#[expect(clippy::cast_precision_loss, reason = "a sparkline")]
pub(super) fn pulse(samples: &[u64]) -> String {
    if samples.len() < 2 {
        return String::new();
    }
    let max = samples.iter().copied().max().unwrap_or(1).max(1) as f32;
    let step = 300.0 / (samples.len() - 1) as f32;
    let mut out = String::new();
    for (i, &s) in samples.iter().enumerate() {
        let x = i as f32 * step;
        let y = 38.0 - (s as f32 / max) * 30.0;
        let _ = write!(out, "{}{x:.1} {y:.1}", if i == 0 { "M" } else { " L" });
    }
    out
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

#[cfg(test)]
mod tests {
    use haul_types::TaskId;

    use super::*;

    #[test]
    fn extensions_and_kinds() {
        assert_eq!(ext_of("rust-1.92.0-aarch64.tar.xz"), "TAR.XZ");
        assert_eq!(ext_of("ubuntu-26.04-desktop-amd64.iso"), "ISO");
        assert_eq!(ext_of("README"), "");
        assert_eq!(kind_of_name("photo.JPG", false), 2);
        assert_eq!(kind_of_name("debian.iso", false), 6);
        assert_eq!(kind_of_name("talk.mp4", false), 0);
        assert_eq!(kind_of_name("some-folder", true), 7);
        assert_eq!(kind_of_name("distro-2026.11.01-x86_64", true), 7);
    }

    #[test]
    fn hosts_drop_user_info() {
        assert_eq!(host("https://user:pw@files.example.org/a/b.zip"), "files.example.org");
        assert_eq!(host("files.example.org/x"), "files.example.org");
    }

    #[test]
    fn letters_skip_symbols() {
        assert_eq!(letter("▤ talks"), "T");
        assert_eq!(letter(""), "·");
    }

    fn done(id: u64, name: &str, finished: u64) -> TaskView {
        TaskView {
            id: TaskId(id),
            url: format!("https://files.example.org/{name}"),
            name: Some(name.into()),
            state: State::Done,
            size: Some(1_000_000),
            finished_at: Some(finished),
            ..TaskView::default()
        }
    }

    #[test]
    fn sections_go_by_day_newest_first() {
        // 2026-12-02 12:00 UTC.
        let now = chrono::DateTime::from_timestamp(1_796_212_800, 0).unwrap();
        let at = |secs_ago: u64| 1_796_212_800 - secs_ago;
        let tasks = [
            done(1, "a.zip", at(3_600)),
            done(2, "b.zip", at(60)),
            done(3, "c.zip", at(86_400)),
            done(4, "d.zip", at(3 * 86_400)),
            done(5, "e.zip", at(30 * 86_400)),
        ];
        let refs: Vec<&TaskView> = tasks.iter().collect();
        let seen = Seen { before: at(7_200), ..Seen::default() };
        let out = sections(&refs, &now, &seen);
        let titles: Vec<&str> = out.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(titles, ["Today", "Yesterday", "This week", "Earlier"]);
        let today: Vec<&str> = out[0].items.iter().map(|i| i.title.as_str()).collect();
        assert_eq!(today, ["b.zip", "a.zip"]);
        // Both of today's are new: the note says so and the items leave it at that.
        assert!(out[0].all_fresh && out[0].note.starts_with("All new"), "{}", out[0].note);
        assert!(!out[1].all_fresh && !out[1].note.contains("new"), "{}", out[1].note);
        assert_eq!(out[0].items[0].when, "1 min ago");
    }

    #[test]
    fn saving_groups_by_what_it_needs() {
        let mut seeding = done(5, "f.iso", 0);
        seeding.kind = Kind::Torrent;
        seeding.torrent = Some(haul_ipc::TorrentStats {
            up: haul_types::Rate(0),
            uploaded: 0,
            seeds: 0,
            peers: 0,
            pieces: Vec::new(),
            piece_count: 0,
            seeding: true,
            files: Vec::new(),
        });
        let tasks = [
            TaskView { id: TaskId(1), state: State::Running, ..TaskView::default() },
            TaskView { id: TaskId(2), state: State::Failed(haul_ipc::Msg::text("x")), ..TaskView::default() },
            TaskView { id: TaskId(3), state: State::Queued, ..TaskView::default() },
            done(4, "e.zip", 0),
            seeding,
        ];
        let refs: Vec<&TaskView> = tasks.iter().collect();
        let items = save_items(&refs, |t| haul_ui_markup::main::RowData {
            id: view::id_key(t.id),
            ..haul_ui_markup::main::RowData::default()
        });
        let shape: Vec<String> =
            items.iter().map(|i| if i.header { i.title.to_string() } else { i.row.id.to_string() }).collect();
        assert_eq!(shape, ["Needs you", "2", "Saving", "1", "Up next", "3", "Sharing back", "5"]);
    }

    #[test]
    fn needs_say_what_to_do() {
        let failed = |msg: haul_ipc::Msg, kind: Kind| TaskView {
            state: State::Failed(msg),
            kind,
            ..TaskView::default()
        };
        assert_eq!(need(&failed(haul_ipc::Msg::new(haul_ipc::LOGIN_NEEDED), Kind::Http)).1, "login");
        assert_eq!(need(&failed(haul_ipc::Msg::new(DUPLICATE), Kind::Http)).1, "allow");
        assert_eq!(need(&failed(haul_ipc::Failure::Forbidden.msg(), Kind::Http)).1, "refresh");
        assert_eq!(need(&failed(haul_ipc::Failure::Refused.msg(), Kind::Http)).1, "resume");
        assert_eq!(need(&failed(haul_ipc::Msg::text("gone"), Kind::Torrent)).1, "resume");
        assert_eq!(need(&TaskView { state: State::Running, ..TaskView::default() }).1, "");
    }

    #[test]
    fn the_save_card_names_what_a_link_is() {
        let snap = Snapshot::default();
        assert!(!save_card("just words", &snap).shown);
        let file = save_card("https://files.example.org/pub/tool-1.0.tar.xz", &snap);
        assert_eq!((file.title.as_str(), file.kind), ("tool-1.0.tar.xz", 3));
        assert!(file.kind_text.ends_with("HTTPS"), "{}", file.kind_text);
        assert_eq!(save_card("magnet:?xt=urn:btih:abc&dn=x", &snap).kind, 7);
        assert!(save_card("https://media.example.org/live/index.m3u8", &snap).kind_text.contains("HLS"));
        let page = save_card("https://videos.example.org/w/abc123", &snap);
        assert!(page.page && !page.note.is_empty(), "no yt-dlp, so the card says how to turn it on");
        let two = save_card("https://a.example.org/x.zip\nhttps://b.example.org/y.zip", &snap);
        assert_eq!(two.kind_text, "2 links");
    }

    #[test]
    fn seen_remembers_and_forgets() {
        let mut seen = Seen { before: 100, ..Seen::default() };
        let task = done(7, "a.zip", 200);
        let snap = Snapshot { tasks: vec![task.clone()], ..Snapshot::default() };
        seen.ids.insert(99);
        assert!(seen.fresh(&task));
        assert!(seen.look(&task, &snap));
        assert!(!seen.fresh(&task) && seen.in_new(&task), "stays in New until the view changes");
        assert_eq!(seen.ids.iter().copied().collect::<Vec<_>>(), [7], "ids of tasks gone are forgotten");
        assert!(!seen.look(&task, &snap), "already seen");
        seen.all(300);
        let later = done(8, "b.zip", 250);
        assert!(!seen.fresh(&later) && !seen.in_new(&task));
    }
}
