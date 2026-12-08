//! Unpacking finished archives with baler: the setting, a task's unpack state and whether baler
//! is installed.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// What happens when an archive finishes downloading.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnpackMode {
    /// Nothing; "Unpack with Baler" stays available on the item.
    Off,
    /// The finished item offers "Unpack with Baler".
    #[default]
    Ask,
    /// Unpacked as soon as it's downloaded (and checked).
    Auto,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UnpackSettings {
    pub mode: UnpackMode,
    /// After a successful unpack the archive (every volume of a split set) goes to the Trash.
    /// Never deleted outright.
    pub trash_archive: bool,
    /// Also unpack archives found inside.
    pub nested: bool,
    /// Without baler installed, archives offer to get it (once; dismissing turns this off).
    pub suggest_baler: bool,
}

impl Default for UnpackSettings {
    fn default() -> Self {
        Self { mode: UnpackMode::Ask, trash_archive: false, nested: false, suggest_baler: true }
    }
}

/// Where a finished archive is with unpacking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnpackState {
    /// Can be unpacked; the item offers it.
    Offered,
    /// A volume of a split set; waiting for this many other volumes (0 when the end isn't known).
    WaitingForParts(u32),
    /// Waiting for another unpack to finish.
    Queued,
    Running,
    /// Encrypted: [`crate::Command::Unpack`] again with a password.
    PasswordNeeded,
    /// The password didn't open it.
    WrongPassword,
    Done {
        /// The file or folder it unpacked into, when baler said.
        into: Option<PathBuf>,
        /// The archive went to the Trash.
        trashed: bool,
        /// Some entries had unsafe names and were skipped.
        partly: bool,
        /// The archive was kept, Trash or not, because the torrent it's in is still seeding.
        #[serde(default)]
        seeding: bool,
        /// Kept for the Trash: the archives go there once the torrent stops seeding (if they're
        /// still there and unchanged).
        #[serde(default)]
        trash_later: bool,
    },
    /// Why.
    Failed(crate::Msg),
}

/// What a task shows about unpacking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnpackView {
    pub state: UnpackState,
    /// The file that's unpacked (the set's first volume for a split set); for a torrent, the
    /// one being unpacked or next.
    pub archive: PathBuf,
    /// A torrent's other archives, unpacked after `archive` in this order.
    #[serde(default)]
    pub more: Vec<PathBuf>,
    /// A torrent's archives unpacked so far.
    #[serde(default)]
    pub unpacked: u32,
}

impl UnpackView {
    pub fn new(state: UnpackState, archive: PathBuf) -> Self {
        Self { state, archive, more: Vec::new(), unpacked: 0 }
    }

    /// Archives in all: one, or a torrent's several.
    pub fn count(&self) -> u32 {
        u32::try_from(self.more.len()).unwrap_or(u32::MAX).saturating_add(self.unpacked).saturating_add(1)
    }
}

/// Whether baler is installed, and getting it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[expect(clippy::struct_excessive_bools, reason = "independent facts about the install")]
pub struct BalerStatus {
    /// `baler` can unpack.
    pub cli: bool,
    /// `baler-gui` can open archives.
    pub gui: bool,
    /// The Flatpak: it can't be given passwords, and sees only folders it's allowed to.
    pub flatpak: bool,
    /// Whether a local installer is available. Otherwise Get Baler opens [`BALER_HOMEPAGE`].
    pub suite: bool,
    /// The local installer is running.
    pub installing: bool,
    /// Why getting baler or opening it failed.
    pub error: Option<crate::Msg>,
}

/// Baler's homepage for manual installation.
pub const BALER_HOMEPAGE: &str = "https://amazynk.com/baler";
