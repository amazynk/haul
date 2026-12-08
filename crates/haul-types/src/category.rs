/// What kind of file a download is, from its extension; finished files can be sorted by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Category {
    Video,
    Audio,
    Archives,
    Documents,
    Programs,
    Other,
}

impl Category {
    pub const ALL: [Self; 6] =
        [Self::Video, Self::Audio, Self::Archives, Self::Documents, Self::Programs, Self::Other];

    /// Classifies a file name or URL by its extension.
    pub fn of(name: &str) -> Self {
        let name = name.split(['?', '#']).next().unwrap_or(name);
        let Some((stem, ext)) = name.rsplit_once('.') else { return Self::Other };
        if is_volume(stem, &ext.to_ascii_lowercase()) {
            return Self::Archives;
        }
        match ext.to_ascii_lowercase().as_str() {
            "mp4" | "mkv" | "webm" | "mov" | "avi" | "m4v" | "wmv" | "flv" | "ts" => Self::Video,
            "mp3" | "flac" | "wav" | "ogg" | "opus" | "m4a" | "aac" => Self::Audio,
            "zip" | "7z" | "rar" | "tar" | "gz" | "tgz" | "xz" | "zst" | "bz2" => Self::Archives,
            "pdf" | "epub" | "doc" | "docx" | "odt" | "txt" | "md" | "csv" | "xls" | "xlsx" | "ppt"
            | "pptx" => Self::Documents,
            "exe" | "msi" | "dmg" | "pkg" | "deb" | "rpm" | "appimage" | "iso" | "apk" | "flatpak" => {
                Self::Programs
            }
            _ => Self::Other,
        }
    }

    /// Display name, also used as the subfolder name.
    pub fn label(self) -> &'static str {
        match self {
            Self::Video => "Video",
            Self::Audio => "Audio",
            Self::Archives => "Archives",
            Self::Documents => "Documents",
            Self::Programs => "Programs",
            Self::Other => "Other",
        }
    }
}

/// Archive types whose split volumes are numbered after them (`x.7z.001`).
const SPLIT: &[&str] = &["7z", "zip", "rar", "tar", "gz", "tgz", "xz", "zst", "bz2"];

/// A volume of a split archive: `x.7z.001`, `x.z01`, `x.r00` (`x.part2.rar` ends in `.rar`).
fn is_volume(stem: &str, ext: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if stem.is_empty() {
        return false;
    }
    if ext.len() == 3 && digits(ext) {
        let inner = stem.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
        return inner.is_some_and(|e| SPLIT.contains(&e.as_str()));
    }
    ext.strip_prefix('z').is_some_and(|n| n.len() >= 2 && digits(n))
        || ext.strip_prefix('r').is_some_and(|n| n.len() == 2 && digits(n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn by_extension() {
        assert_eq!(Category::of("ubuntu-26.04-desktop-amd64.iso"), Category::Programs);
        assert_eq!(Category::of("climate.tar.zst"), Category::Archives);
        assert_eq!(Category::of("Talk.MP4"), Category::Video);
        assert_eq!(Category::of("song.opus"), Category::Audio);
        assert_eq!(Category::of("https://x.org/a.pdf?sig=1"), Category::Documents);
        assert_eq!(Category::of("README"), Category::Other);
        assert_eq!(Category::of("data.bin"), Category::Other);
    }

    #[test]
    fn split_archive_volumes_are_archives() {
        for name in
            ["big.7z.001", "Big.7Z.012", "set.z01", "set.Z12", "show.part2.rar", "old.r00", "x.tar.gz.003"]
        {
            assert_eq!(Category::of(name), Category::Archives, "{name}");
        }
        for name in ["clip.mkv.001", "notes.001", ".z01", "a.r0", "b.r123", "zoo.zz1"] {
            assert_ne!(Category::of(name), Category::Archives, "{name}");
        }
    }

    #[test]
    fn labels_are_distinct() {
        let labels: std::collections::HashSet<_> = Category::ALL.iter().map(|c| c.label()).collect();
        assert_eq!(labels.len(), Category::ALL.len());
    }
}
