//! Watching playlists and channels for new videos: a playlist videos were added from is
//! remembered with its format, folder and "at most", and a watched one is listed again when
//! it's due (checked on the host's upkeep tick, so a check missed while Haul wasn't running
//! happens on the next start). Only sites the policy allows are listed, checked again at every
//! run; listings take turns and sleep between requests like any other; videos already in the
//! download archive, already in the list, or known when the playlist was added are skipped.
//! A check adds at most the watch's "at most"; the other new videos wait, and later checks add
//! them (up to that many each, or all at once when asked) for as long as they're listed.

use std::collections::{BTreeSet, HashSet};

use haul_ipc::{AddRequest, Msg, Watch, WatchedPlaylist};
use haul_media::{
    policy::{self, State},
    ytdlp::{self, Listing},
};
use haul_types::{MediaSpec, StreamFormat};
use serde::{Deserialize, Serialize};

use super::{
    Host,
    playlist::{ARCHIVE, MAX_LISTED, read_archive},
};
use crate::{runner::Event, until::unix_now};

const KEY: &str = "playlists";

/// A playlist videos were added from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Follow {
    pub(crate) group: u64,
    pub(crate) title: String,
    pub(crate) url: String,
    /// yt-dlp's extractor for the playlist, for the site policy.
    pub(crate) extractor: String,
    pub(crate) site: String,
    /// The format selector chosen when it was added.
    pub(crate) format: Option<String>,
    /// Folder, queue and priority chosen when it was added (never headers or a login).
    pub(crate) request: AddRequest,
    pub(crate) watch: Option<Watch>,
    /// Unix seconds of the last check, or of the add.
    pub(crate) checked: u64,
    pub(crate) runs: u64,
    pub(crate) found: u32,
    pub(crate) error: Option<Msg>,
    /// Videos (archive lines, or ids) listed before: never added by a check, unless pending.
    pub(crate) known: BTreeSet<String>,
    /// New videos a check found but held back by "at most": the next checks add them.
    pub(crate) pending: BTreeSet<String>,
}

impl Follow {
    /// Due at `now`, checking at most every `shortest` seconds.
    fn due(&self, now: u64, shortest: u64) -> bool {
        self.watch.is_some_and(|w| now >= self.checked.saturating_add(w.every.max(shortest)))
    }
}

#[derive(Debug, Default)]
pub(crate) struct Follows {
    pub(crate) list: Vec<Follow>,
    /// Groups being listed now.
    checking: HashSet<u64>,
    /// Groups whose next (or running) check adds every new video, "at most" or not.
    catch_up: HashSet<u64>,
}

impl Follows {
    pub(crate) fn views(&self) -> Vec<WatchedPlaylist> {
        self.list
            .iter()
            .map(|f| WatchedPlaylist {
                group: f.group,
                title: f.title.clone(),
                url: f.url.clone(),
                site: f.site.clone(),
                watch: f.watch,
                checked: (f.checked > 0).then_some(f.checked),
                checking: self.checking.contains(&f.group),
                runs: f.runs,
                found: f.found,
                error: f.error.clone(),
                pending: u32::try_from(f.pending.len()).unwrap_or(u32::MAX),
            })
            .collect()
    }
}

/// How a video is told apart from the others: its archive line, else its id.
fn key(e: &haul_ipc::PlaylistEntry) -> String {
    e.extractor.as_deref().map_or_else(|| e.id.clone(), |x| ytdlp::archive_line(x, &e.id))
}

impl Host {
    pub(super) fn load_follows(&mut self) {
        self.follows.list = self.store.setting(KEY).ok().flatten().unwrap_or_default();
    }

    fn save_follows(&mut self) {
        // A playlist nobody watches is forgotten once none of its videos are left.
        let groups: HashSet<u64> = self
            .tasks
            .iter()
            .filter(|t| t.listed())
            .filter_map(|t| t.meta.group.as_ref().map(|g| g.id))
            .collect();
        self.follows.list.retain(|f| f.watch.is_some() || groups.contains(&f.group));
        if let Err(e) = self.store.set_setting(KEY, &self.follows.list) {
            tracing::warn!(error = %e, "could not save the playlists");
        }
    }

    /// Remembers a playlist videos were just added from.
    pub(super) fn follow(
        &mut self,
        playlist: &haul_ipc::PlaylistInfo,
        group: &haul_ipc::TaskGroup,
        site: &str,
        format: Option<String>,
        request: AddRequest,
        watch: Option<Watch>,
    ) {
        let follow = Follow {
            group: group.id,
            title: group.title.clone(),
            url: playlist.url.clone(),
            extractor: playlist.extractor.clone(),
            site: site.to_owned(),
            format,
            request,
            watch: watch.map(clamp),
            checked: unix_now(),
            known: playlist.entries.iter().map(key).collect(),
            ..Follow::default()
        };
        self.follows.list.retain(|f| f.group != group.id);
        self.follows.list.push(follow);
        self.save_follows();
    }

    /// `Command::WatchPlaylist`.
    pub(super) fn set_watch(&mut self, group: u64, watch: Option<Watch>) {
        let Some(f) = self.follows.list.iter_mut().find(|f| f.group == group) else { return };
        if watch.is_some() && policy::verdict(&f.extractor, &f.url).state != State::Allowed {
            tracing::warn!(site = f.site, "refused to watch a playlist from a single-only site");
            return;
        }
        // Turning it on counts from now: the first check comes one interval later.
        if f.watch.is_none() && watch.is_some() {
            f.checked = unix_now();
        }
        f.watch = watch.map(|w| clamp(Watch { max: w.max.or(f.watch.and_then(|o| o.max)), ..w }));
        f.error = None;
        self.save_follows();
    }

    /// `Command::CheckPlaylist`, or with `all` `Command::CatchUpPlaylist`: that check adds
    /// every new video (a check already running does, when it ends).
    pub(super) fn check_playlist(&mut self, group: u64, all: bool) {
        if self.follows.list.iter().any(|f| f.group == group && f.watch.is_some()) {
            if all {
                self.follows.catch_up.insert(group);
            }
            self.start_check(group);
        }
    }

    /// Starts the checks that came due; true if clients should hear.
    pub(super) fn check_due_playlists(&mut self) -> bool {
        let (now, shortest) = (unix_now(), self.config.shortest_watch.as_secs());
        let due: Vec<u64> = self
            .follows
            .list
            .iter()
            .filter(|f| f.due(now, shortest) && !self.follows.checking.contains(&f.group))
            .map(|f| f.group)
            .collect();
        for &group in &due {
            self.start_check(group);
        }
        !due.is_empty()
    }

    fn start_check(&mut self, group: u64) {
        if self.closing || self.follows.checking.contains(&group) {
            return;
        }
        let Some(i) = self.follows.list.iter().position(|f| f.group == group) else { return };
        let (url, extractor) = (self.follows.list[i].url.clone(), self.follows.list[i].extractor.clone());
        // The policy may have changed since it was added (a newer Haul, say).
        let verdict = policy::verdict(&extractor, &url);
        if verdict.state != State::Allowed {
            self.check_failed(i, Msg::new("playlist-not-allowed").with("site", &verdict.site));
            return;
        }
        let Some(ytdlp) = self.ytdlp_for_use() else {
            self.check_failed(i, Msg::new("ytdlp-missing"));
            return;
        };
        self.follows.checking.insert(group);
        let lister = self.lister();
        let events = self.events.clone();
        tracing::info!(group, site = verdict.site, "checking a playlist for new videos");
        tokio::spawn(async move {
            let result = {
                let _turn = lister.turn.lock().await;
                let listing = Listing { sleep: lister.sleep, max: Some(MAX_LISTED) };
                ytdlp::list(&ytdlp, &url, &[], listing).await.map_err(|e| Msg::from_ytdlp(&e.to_string()))
            };
            let _ = events.send(Event::Checked(group, result));
        });
    }

    fn check_failed(&mut self, i: usize, why: Msg) {
        self.follows.catch_up.remove(&self.follows.list[i].group);
        let f = &mut self.follows.list[i];
        tracing::warn!(group = f.group, error = %why, "couldn't check a playlist");
        f.checked = unix_now();
        f.runs += 1;
        f.found = 0;
        f.error = Some(why);
        self.save_follows();
    }

    /// A watched playlist was listed: what's new is added like the first videos were.
    pub(super) fn playlist_checked(&mut self, group: u64, result: Result<ytdlp::Playlist, Msg>) {
        self.follows.checking.remove(&group);
        let Some(i) = self.follows.list.iter().position(|f| f.group == group) else { return };
        if self.follows.list[i].watch.is_none() {
            self.follows.catch_up.remove(&group);
            return;
        }
        let listed = match result {
            Ok(listed) => listed,
            Err(e) => return self.check_failed(i, e),
        };
        let f = &self.follows.list[i];
        let verdict = policy::verdict(&listed.extractor, &f.url);
        if verdict.state != State::Allowed {
            let why = Msg::new("playlist-not-allowed").with("site", &verdict.site);
            return self.check_failed(i, why);
        }
        let archive = self.config.playlists.as_ref().map(|d| d.join(ARCHIVE));
        let seen = archive.as_deref().map_or_default(read_archive);
        let entries: Vec<_> = listed.entries.into_iter().map(|e| super::playlist::entry(e, &seen)).collect();
        let in_list: HashSet<String> = self
            .tasks
            .iter()
            .filter(|t| t.listed())
            .flat_map(|t| [Some(t.record.url.clone()), t.meta.archive_line.clone()])
            .flatten()
            .collect();
        let all = self.follows.catch_up.remove(&group);
        let max = f.watch.and_then(|w| w.max).filter(|_| !all).map_or(usize::MAX, |m| m as usize);
        // New since the last check, or waiting from an earlier one; in the listing's order. A
        // waiting video that's no longer listed (or was downloaded meanwhile) stops waiting.
        let mut new: Vec<_> = entries
            .iter()
            .filter(|e| !e.seen && (!f.known.contains(&key(e)) || f.pending.contains(&key(e))))
            .filter(|e| !in_list.contains(&e.url) && !in_list.contains(&key(e)))
            .cloned()
            .collect();
        let pending: BTreeSet<String> = new.split_off(max.min(new.len())).iter().map(key).collect();
        let group_view = haul_ipc::TaskGroup { id: f.group, title: f.title.clone() };
        let (format, request) = (f.format.clone(), f.request.clone());
        let added =
            self.add_to_group(&group_view, new, format, &request, &MediaSpec::new(StreamFormat::Page, None));
        let f = &mut self.follows.list[i];
        f.known.extend(entries.iter().map(key));
        f.checked = unix_now();
        f.runs += 1;
        f.found = added;
        f.pending = pending;
        f.error = None;
        tracing::info!(group, added, waiting = f.pending.len(), "checked a playlist");
        self.save_follows();
        self.save_meta();
    }
}

/// No interval of zero, and "at most 0" is no limit.
fn clamp(w: Watch) -> Watch {
    Watch { every: w.every.max(1), max: w.max.filter(|&m| m > 0) }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_unknown_sites_reason_is_the_message_tables() {
        assert_eq!(haul_ipc::msg::english("policy-unknown"), Some(haul_media::policy::UNKNOWN));
    }
}
