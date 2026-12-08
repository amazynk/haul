//! Whole playlists and channels through yt-dlp, only where the site policy allows it: listed
//! one at a time and slowly, added as single videos grouped under the playlist, and remembered
//! in a download archive so a channel downloaded again only offers what's new.

use std::{
    collections::HashSet,
    io::Write as _,
    path::{Path, PathBuf},
    sync::Arc,
};

use haul_ipc::{AddRequest, BulkPolicy, Msg, PageInfo, PlaylistAdd, PlaylistEntry, PlaylistInfo, TaskGroup};
use haul_media::{
    policy::{self, State},
    ytdlp::{self, Listing},
};
use haul_types::{MediaSpec, StreamFormat};

use super::Host;

/// A playlist lists at most this many videos.
pub(super) const MAX_LISTED: u32 = 2000;
/// Seconds yt-dlp waits between requests while listing; longer in polite mode.
const LIST_SLEEP: f64 = 1.0;
const POLITE_LIST_SLEEP: f64 = 3.0;
/// yt-dlp-format download archive in the playlists folder.
pub(super) const ARCHIVE: &str = "archive.txt";

/// What listing a page needs besides yt-dlp.
#[derive(Debug, Clone)]
pub(super) struct Lister {
    pub(super) sleep: f64,
    pub(super) archive: Option<PathBuf>,
    /// Held while listing, so playlists are listed one at a time.
    pub(super) turn: Arc<tokio::sync::Mutex<()>>,
}

/// Asks yt-dlp about a page; a playlist is listed only if its site allows whole playlists.
pub(super) async fn resolve_page(
    ytdlp: &Path,
    url: &str,
    headers: &[(String, String)],
    lister: Lister,
) -> Result<PageInfo, Msg> {
    let info = ytdlp::resolve(ytdlp, url, headers).await.map_err(|e| Msg::from_ytdlp(&e.to_string()))?;
    let Some(found) = info.playlist.clone() else { return Ok(super::streaming::page_info(info)) };
    let verdict = policy::verdict(&found.extractor, url);
    let mut playlist = PlaylistInfo {
        url: url.to_owned(),
        title: found.title,
        id: found.id,
        extractor: found.extractor,
        site: verdict.site,
        policy: match verdict.state {
            State::Allowed => BulkPolicy::Allowed,
            State::SingleOnly => BulkPolicy::SingleOnly,
        },
        reason: verdict.reason,
        reason_id: verdict.reason_id,
        source: verdict.source,
        entries: Vec::new(),
    };
    if playlist.policy == BulkPolicy::Allowed {
        let full = {
            let _turn = lister.turn.lock().await;
            let listing = Listing { sleep: lister.sleep, max: Some(MAX_LISTED) };
            ytdlp::list(ytdlp, url, headers, listing).await.map_err(|e| Msg::from_ytdlp(&e.to_string()))?
        };
        let seen = lister.archive.as_deref().map_or_default(read_archive);
        playlist.title = full.title.or(playlist.title);
        playlist.id = full.id.or(playlist.id);
        playlist.entries = full.entries.into_iter().map(|e| entry(e, &seen)).collect();
    }
    Ok(PageInfo { title: playlist.title.clone(), playlist: Some(playlist), ..PageInfo::default() })
}

#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "display values")]
pub(super) fn entry(e: ytdlp::Entry, seen: &HashSet<String>) -> PlaylistEntry {
    let line = e.extractor.as_deref().map(|x| ytdlp::archive_line(x, &e.id));
    PlaylistEntry {
        seen: line.is_some_and(|l| seen.contains(&l)),
        id: e.id,
        url: e.url,
        title: e.title,
        duration: e.duration.map(|d| d.round() as u64),
        size: e.size,
        date: e.date,
        extractor: e.extractor,
    }
}

pub(super) fn read_archive(path: &Path) -> HashSet<String> {
    std::fs::read_to_string(path).map_or_default(|text| text.lines().map(|l| l.trim().to_owned()).collect())
}

impl Host {
    /// How pages are listed right now.
    pub(super) fn lister(&self) -> Lister {
        Lister {
            sleep: if self.settings.polite.enabled { POLITE_LIST_SLEEP } else { LIST_SLEEP },
            archive: self.config.playlists.as_ref().map(|d| d.join(ARCHIVE)),
            turn: Arc::clone(&self.listing),
        }
    }

    /// `Command::AddPlaylist`: each chosen video as a single-video download, one group; with
    /// `watch`, the playlist is checked for new videos from now on.
    pub(super) fn add_playlist(&mut self, add: PlaylistAdd) {
        let PlaylistAdd { playlist, entries, format, request, watch } = add;
        let verdict = policy::verdict(&playlist.extractor, &playlist.url);
        if verdict.state != State::Allowed {
            tracing::warn!(site = verdict.site, "refused to add a whole playlist from a single-only site");
            return;
        }
        let next =
            self.tasks.iter().filter_map(|t| t.meta.group.as_ref().map(|g| g.id)).max().unwrap_or(0) + 1;
        let next = self.follows.list.iter().map(|f| f.group + 1).fold(next, u64::max);
        let group = TaskGroup {
            id: next.max(crate::until::unix_now()),
            title: playlist.title.clone().unwrap_or_else(|| verdict.site.clone()),
        };
        let media = MediaSpec::new(StreamFormat::Page, None);
        let request = AddRequest { headers: Vec::new(), credentials: None, ..request };
        self.add_to_group(&group, entries, format.clone(), &request, &media);
        self.follow(&playlist, &group, &verdict.site, format, request, watch);
        self.save_meta();
    }

    /// Adds `entries` as single videos in `format` under `group`; how many were added.
    pub(super) fn add_to_group(
        &mut self,
        group: &TaskGroup,
        entries: Vec<PlaylistEntry>,
        format: Option<String>,
        request: &AddRequest,
        media: &MediaSpec,
    ) -> u32 {
        let media = MediaSpec { format_id: format.filter(|f| !f.is_empty()), ..media.clone() };
        let mut added = 0;
        for e in entries.into_iter().take(MAX_LISTED as usize).filter(|e| e.url.starts_with("http")) {
            let before = self.tasks.len();
            self.add_request(
                AddRequest { url: e.url.clone(), media: Some(media.clone()), ..request.clone() },
                false,
            );
            if self.tasks.len() > before
                && let Some(task) = self.tasks.last_mut()
            {
                task.meta.group = Some(group.clone());
                task.meta.archive_line = e.extractor.as_deref().map(|x| ytdlp::archive_line(x, &e.id));
                added += 1;
            }
        }
        added
    }

    /// A playlist video finished: it goes in the download archive.
    pub(super) fn archive_entry(&self, i: usize) {
        let (Some(line), Some(dir)) = (&self.tasks[i].meta.archive_line, &self.config.playlists) else {
            return;
        };
        let path = dir.join(ARCHIVE);
        if read_archive(&path).contains(line) {
            return;
        }
        let written = std::fs::create_dir_all(dir).and_then(|()| {
            let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
            writeln!(file, "{line}")
        });
        if let Err(e) = written {
            tracing::warn!(error = %e, "could not note the video in the playlist archive");
        }
    }
}
