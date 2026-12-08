use std::path::PathBuf;

use haul_types::Rate;
use librqbit::{ManagedTorrent, TorrentStatsState};

/// What a torrent is doing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    /// Checking the pieces already on disk.
    Checking,
    Downloading,
    /// Everything is here; uploading to others.
    Seeding,
    Paused,
    Failed(String),
}

/// One file of a torrent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStatus {
    /// Relative to the torrent's root.
    pub path: PathBuf,
    pub size: u64,
    pub done: u64,
}

/// A snapshot of one torrent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub phase: Phase,
    pub name: Option<String>,
    /// The single file, or the folder holding a multi-file torrent.
    pub path: Option<PathBuf>,
    pub size: u64,
    pub done: u64,
    /// Uploaded since the torrent last started.
    pub uploaded: u64,
    pub down: Rate,
    pub up: Rate,
    pub seeds: u32,
    /// Connected peers, seeds included.
    pub peers: u32,
    pub piece_count: u32,
    /// One bit per piece, LSB first. Approximate: librqbit doesn't expose its piece bitfield, so
    /// each file's done bytes fill its pieces from the start (its piece picker mostly works in
    /// order).
    pub pieces: Vec<u8>,
    pub files: Vec<FileStatus>,
}

impl Status {
    pub(crate) fn of(torrent: &ManagedTorrent) -> Self {
        let raw = torrent.stats();
        let phase = match (&raw.state, &raw.error) {
            // A write still in flight when it was paused fails it; starting again recovers.
            (TorrentStatsState::Error, _) if torrent.is_paused() => Phase::Paused,
            (TorrentStatsState::Error, error) => {
                Phase::Failed(error.clone().unwrap_or_else(|| "torrent failed".to_owned()))
            }
            (TorrentStatsState::Initializing { .. }, _) => Phase::Checking,
            (TorrentStatsState::Paused, _) => Phase::Paused,
            (TorrentStatsState::Live, _) if raw.finished => Phase::Seeding,
            (TorrentStatsState::Live, _) => Phase::Downloading,
        };
        let (down, up, seeds, live) = raw.live.as_ref().map_or((0, 0, 0, 0), |l| {
            let peers = &l.snapshot.peer_stats;
            (l.download_speed.as_bytes(), l.upload_speed.as_bytes(), peers.live_seeders, peers.live)
        });
        let folder = torrent.output_folder().to_path_buf();
        let layout = torrent
            .with_metadata(|m| {
                let files = m.file_infos.clone();
                let single = files.len() == 1;
                (files, m.info.lengths().total_pieces(), single)
            })
            .ok();
        let mut status = Self {
            phase,
            name: torrent.name(),
            path: None,
            size: raw.total_bytes,
            done: raw.progress_bytes,
            uploaded: raw.uploaded_bytes,
            down: Rate(down),
            up: Rate(up),
            seeds,
            peers: live,
            piece_count: 0,
            pieces: Vec::new(),
            files: Vec::new(),
        };
        let Some((files, piece_count, single)) = layout else { return status };
        status.path = Some(match files.first() {
            Some(f) if single => folder.join(&f.relative_filename),
            _ => folder,
        });
        status.piece_count = piece_count;
        status.pieces = vec![0; piece_count.div_ceil(8) as usize];
        for (i, file) in files.iter().enumerate().filter(|(_, f)| !f.attrs.padding) {
            let done = raw.file_progress.get(i).copied().unwrap_or(0).min(file.len);
            let range = &file.piece_range;
            let have = if file.len == 0 {
                0
            } else {
                u32::try_from(u128::from(range.len() as u64) * u128::from(done) / u128::from(file.len))
                    .unwrap_or(0)
            };
            for piece in range.start..range.start + have {
                if let Some(byte) = status.pieces.get_mut((piece / 8) as usize) {
                    *byte |= 1 << (piece % 8);
                }
            }
            status.files.push(FileStatus { path: file.relative_filename.clone(), size: file.len, done });
        }
        status
    }

    /// Uploaded over size; 0 for an empty torrent.
    #[expect(clippy::cast_precision_loss, reason = "a ratio")]
    pub fn ratio(&self) -> f64 {
        if self.size == 0 { 0.0 } else { self.uploaded as f64 / self.size as f64 }
    }
}
