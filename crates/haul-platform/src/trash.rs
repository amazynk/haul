//! Moving files to the Trash (Recycle Bin on Windows) instead of deleting them, so a mistake can
//! be undone from the file manager.

use std::{fmt, io, path::Path};

/// Where unwanted files go. Tests use a fake that never touches the real Trash.
pub trait Trash: Send + Sync + fmt::Debug {
    fn trash(&self, path: &Path) -> io::Result<()>;
}

/// The desktop's Trash: the freedesktop.org trash on Linux, the Finder's on macOS, the Recycle
/// Bin on Windows.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemTrash;

impl Trash for SystemTrash {
    fn trash(&self, path: &Path) -> io::Result<()> {
        trash::delete(path).map_err(io::Error::other)
    }
}
