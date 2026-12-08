use serde::{Deserialize, Serialize};

/// A streaming video manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StreamFormat {
    /// `.m3u8` playlist.
    Hls,
    /// `.mpd` manifest.
    Dash,
    /// A web page with a video, resolved by yt-dlp.
    Page,
}

/// Download the video behind a manifest instead of the manifest itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaSpec {
    pub format: StreamFormat,
    /// Peak bandwidth (bits/s) of the chosen variant; the best one when `None`.
    #[serde(default)]
    pub variant: Option<u64>,
    /// For a `Page`: the yt-dlp format to fetch (e.g. `137+140`); its best when `None`.
    #[serde(default)]
    pub format_id: Option<String>,
    /// For a live stream: stop recording after this many seconds; until stopped when `None`.
    #[serde(default)]
    pub record_secs: Option<u64>,
}

impl MediaSpec {
    pub fn new(format: StreamFormat, variant: Option<u64>) -> Self {
        Self { format, variant, format_id: None, record_secs: None }
    }
}
