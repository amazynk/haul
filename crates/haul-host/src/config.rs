use std::{path::PathBuf, sync::Arc, time::Duration};

use haul_engine::{Options, boot_id};
use haul_ftp::SftpConfig;
use haul_http::HttpConfig;
use haul_platform::{Native, System};
use haul_store::Vault;

use crate::{
    polite::{LatencyProbe, TcpProbe},
    retry::RetryPolicy,
};

#[derive(Debug, Clone)]
pub struct HostConfig {
    /// Where downloads go unless the request or the settings name a directory.
    pub download_dir: PathBuf,
    /// Downloads running at once until the user changes it; the rest wait in queue order.
    pub max_active: usize,
    /// Until the user changes it: choose downloads at once and connections per file by
    /// measuring, instead of `max_active` and `options.max_connections`.
    pub auto: bool,
    /// Engine settings for every download; `link_capacity` comes from the store, and
    /// `max_connections` until the user changes it.
    pub options: Options,
    /// Base HTTP settings; each task adds its own headers.
    pub http: HttpConfig,
    /// Power, network and sleep; tests use a fake.
    pub system: Arc<dyn System>,
    /// "Sleep when done" waits this long after the queue empties, in case more arrives.
    pub sleep_grace: Duration,
    /// How often "pause until" conditions are checked.
    pub poll_every: Duration,
    /// How often "finish by" pacing is recomputed.
    pub pace_every: Duration,
    /// `BitTorrent` session settings; its directory belongs beside the store. `None`: torrent
    /// links fail.
    pub torrents: Option<haul_torrent::Config>,
    /// Whole downloads are tried again after temporary failures.
    pub retry: RetryPolicy,
    /// A finished torrent whose seeding can't start (the session won't open, say) is tried
    /// again like this before seeding ends for good.
    pub seed_retry: RetryPolicy,
    /// Saved site logins; the store's own table when `None`.
    pub vault: Option<Arc<dyn Vault>>,
    /// Keys and known hosts for `sftp://` links; each task adds its login.
    pub sftp: SftpConfig,
    /// `None` finds `ffmpeg` on PATH; a path that isn't a file means none.
    pub ffmpeg: Option<PathBuf>,
    /// A yt-dlp to use whatever else is installed; a path that isn't a file means none. When
    /// `None`, Haul's own copy in `tools`, else `yt-dlp` on PATH.
    pub ytdlp: Option<PathBuf>,
    /// Where Haul keeps the tools it downloads itself (`<data>/tools`); `None` turns that off.
    pub tools: Option<PathBuf>,
    /// The yt-dlp release that "Get yt-dlp" downloads from: a folder with the standalone
    /// builds and `SHA2-256SUMS`.
    pub ytdlp_releases: String,
    /// Polite mode's round-trip measurement; tests use a fake.
    pub latency: Arc<dyn LatencyProbe>,
    /// How often polite mode measures.
    pub probe_every: Duration,
    /// How often weighted shares and diagnoses are refreshed.
    pub balance_every: Duration,
    /// LAN sharing's listener, state folder and default name; `None` leaves it unavailable.
    pub lan: Option<haul_lan::Config>,
    /// Search paths for Baler and its installer.
    pub baler_places: haul_unpack::Places,
    /// A baler to use whatever else is installed; a path that isn't a file means none.
    pub baler: Option<PathBuf>,
    /// Runs Baler and its installer.
    pub runner: Arc<dyn haul_unpack::Runner>,
    /// Where unpacked archives go when asked; tests use a fake.
    pub trash: Arc<dyn haul_platform::trash::Trash>,
    /// Folder of Haul's playlist download archive (`<data>/playlists`), so a channel downloaded
    /// again only offers what's new; `None` remembers nothing.
    pub playlists: Option<PathBuf>,
    /// Watched playlists are checked at most this often, whatever a client asks for.
    pub shortest_watch: Duration,
}

impl HostConfig {
    pub fn new(download_dir: impl Into<PathBuf>) -> Self {
        Self {
            download_dir: download_dir.into(),
            max_active: 3,
            auto: true,
            options: Options { boot_id: boot_id(), ..Options::default() },
            http: HttpConfig::default(),
            system: Arc::new(Native),
            sleep_grace: Duration::from_secs(30),
            poll_every: Duration::from_secs(5),
            pace_every: Duration::from_secs(3),
            torrents: None,
            retry: RetryPolicy::default(),
            seed_retry: RetryPolicy::seeding(),
            vault: None,
            sftp: SftpConfig::default(),
            ffmpeg: None,
            ytdlp: None,
            tools: None,
            ytdlp_releases: haul_media::managed::RELEASES.to_owned(),
            latency: Arc::new(TcpProbe),
            probe_every: Duration::from_secs(1),
            balance_every: Duration::from_millis(500),
            lan: None,
            baler_places: haul_unpack::Places::system(),
            baler: None,
            runner: Arc::new(haul_unpack::ProcessRunner::default()),
            trash: Arc::new(haul_platform::trash::SystemTrash),
            playlists: None,
            shortest_watch: Duration::from_hours(1),
        }
    }
}
