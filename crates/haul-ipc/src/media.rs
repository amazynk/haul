//! What yt-dlp found on a video page, for clients to offer a choice of formats, and which
//! yt-dlp Haul uses.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// `PageMedia::result` error when yt-dlp isn't installed.
pub const NO_YTDLP: &str = "this page needs yt-dlp, which isn't installed";

/// The answer to [`crate::Command::ResolveMedia`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageMedia {
    pub url: String,
    /// `None` while yt-dlp is still looking; `Err` says why it failed (`ytdlp-missing` when
    /// it's missing).
    pub result: Option<Result<PageInfo, crate::Msg>>,
    /// Sent from the browser to pick videos from ([`crate::Command::PickPlaylist`]): clients
    /// open their picker for it.
    #[serde(default)]
    pub pick: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PageInfo {
    pub title: Option<String>,
    /// Seconds.
    pub duration: Option<u64>,
    pub formats: Vec<PageFormat>,
    /// What yt-dlp would pick, e.g. `137+140` (video and audio merged); also what's fetched
    /// when the request names no format.
    pub best: Option<String>,
    /// A live stream: it records until it ends or is stopped, or for
    /// [`haul_types::MediaSpec::record_secs`].
    pub live: bool,
    /// The link is an HLS or DASH manifest rather than a page: add it with this format, and the
    /// formats' ids are variant bandwidths for [`haul_types::MediaSpec::variant`] (`best` is
    /// empty for the best one).
    pub stream: Option<haul_types::StreamFormat>,
    /// The link is a playlist or channel rather than one video.
    pub playlist: Option<PlaylistInfo>,
}

/// Whether Haul offers to download a whole playlist or channel from a site. Sites whose terms
/// forbid downloading or automated access, and sites Haul knows nothing about, are
/// `SingleOnly`: one video at a time, as on any page.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum BulkPolicy {
    Allowed,
    #[default]
    SingleOnly,
}

/// A playlist or channel yt-dlp found, listed only where [`BulkPolicy::Allowed`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlaylistInfo {
    /// The playlist or channel's link.
    pub url: String,
    pub title: Option<String>,
    /// yt-dlp's id for the playlist or channel.
    pub id: Option<String>,
    /// yt-dlp's extractor, e.g. `ArchiveOrg`.
    pub extractor: String,
    /// The site, as the policy names it (e.g. `Internet Archive`), or the extractor if it's unknown.
    pub site: String,
    pub policy: BulkPolicy,
    /// Why, in plain words (English): what the site's terms say, or that Haul doesn't know the
    /// site.
    pub reason: String,
    /// The reason's message id, for clients to show it in their language (`policy-<site>`).
    pub reason_id: String,
    /// The terms page the reason comes from.
    pub source: Option<String>,
    /// Empty unless allowed.
    pub entries: Vec<PlaylistEntry>,
}

/// One video of a playlist.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlaylistEntry {
    /// yt-dlp's id of the video.
    pub id: String,
    /// The video's own page, added as a single video.
    pub url: String,
    pub title: Option<String>,
    /// Seconds.
    pub duration: Option<u64>,
    /// Bytes, when the listing says.
    pub size: Option<u64>,
    /// `YYYYMMDD`, when the listing says.
    pub date: Option<String>,
    /// yt-dlp's extractor for the video (for its download archive).
    pub extractor: Option<String>,
    /// Downloaded before, according to Haul's download archive.
    pub seen: bool,
}

/// One format; pass its `id` (or `video+audio` ids) as [`haul_types::MediaSpec::format_id`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PageFormat {
    pub id: String,
    pub ext: String,
    /// yt-dlp's label, e.g. `1080p`.
    pub note: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Kbit/s.
    pub bitrate: Option<u64>,
    pub size: Option<u64>,
    pub video: bool,
    pub audio: bool,
}

/// Which yt-dlp Haul uses, and Haul's own copy ([`crate::Command::InstallYtdlp`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct YtdlpStatus {
    /// The copy Haul will use; `None` when there is none (pages then fail with [`NO_YTDLP`]).
    pub active: Option<YtdlpCopy>,
    /// Haul's own copy, if installed.
    pub managed: Option<YtdlpCopy>,
    /// An install or update in progress.
    pub job: Option<YtdlpJob>,
    /// Why the last install or update failed.
    pub error: Option<crate::Msg>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct YtdlpCopy {
    pub path: PathBuf,
    /// From `yt-dlp --version`, once known.
    pub version: Option<String>,
    pub source: YtdlpSource,
}

/// Where a copy of yt-dlp comes from; Haul uses the first of these that exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum YtdlpSource {
    /// Named in Haul's configuration.
    Configured,
    /// Haul's own copy, in its data folder.
    Managed,
    /// Found on PATH (including the copy bundled in the Flatpak).
    System,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum YtdlpJob {
    /// Bytes of the release download so far.
    Downloading { done: u64, total: Option<u64> },
    /// Checking the download against the release's checksums.
    Verifying,
    /// `yt-dlp -U` is running on Haul's own copy.
    Updating,
}

/// What [`crate::Command::AddPlaylist`] adds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistAdd {
    pub playlist: PlaylistInfo,
    /// The chosen entries, in the order they should download.
    pub entries: Vec<PlaylistEntry>,
    /// A yt-dlp format selector applied to every video; its best when `None`.
    pub format: Option<String>,
    /// Folder, queue, priority and the like, for every video.
    pub request: crate::AddRequest,
    /// Also check the playlist for new videos from now on, with the same format and folder.
    #[serde(default)]
    pub watch: Option<Watch>,
}

/// Checking a playlist or channel for new videos now and then
/// ([`crate::Command::WatchPlaylist`]); only while its site's [`BulkPolicy`] allows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Watch {
    /// Seconds between checks ([`WATCH_DAILY`] unless chosen otherwise).
    pub every: u64,
    /// At most this many new videos are added per check (the picker's "at most"); the rest
    /// wait, and the next checks add up to this many more of them until they're all added
    /// ([`WatchedPlaylist::pending`]).
    pub max: Option<u32>,
}

/// Checks once a day.
pub const WATCH_DAILY: u64 = 86_400;

impl Default for Watch {
    fn default() -> Self {
        Self { every: WATCH_DAILY, max: None }
    }
}

/// A playlist or channel videos were added from, and whether it's watched for new ones.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WatchedPlaylist {
    /// The group its videos are in.
    pub group: u64,
    pub title: String,
    pub url: String,
    /// The site, as the policy names it.
    pub site: String,
    /// `None` when it isn't watched.
    pub watch: Option<Watch>,
    /// Unix seconds of the last check (or of the add).
    pub checked: Option<u64>,
    /// Being listed now.
    pub checking: bool,
    /// Checks finished so far; it goes up by one with each (clients tell news by it).
    pub runs: u64,
    /// New videos the last check added.
    pub found: u32,
    /// Why the last check didn't work.
    pub error: Option<crate::Msg>,
    /// New videos found but held back by [`Watch::max`]; the next checks add them
    /// ([`crate::Command::CatchUpPlaylist`] adds them all at once).
    pub pending: u32,
}
