//! Categories derived from the file extension.

use crate::i18n::tr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Category {
    Video,
    Audio,
    Archives,
    Documents,
    Programs,
    Other,
}

impl Category {
    pub(super) const ALL: [Self; 6] =
        [Self::Video, Self::Audio, Self::Archives, Self::Documents, Self::Programs, Self::Other];

    /// The same as the host sorts by (split archive volumes are archives too).
    pub(super) fn of(name: &str) -> Self {
        match haul_types::Category::of(name) {
            haul_types::Category::Video => Self::Video,
            haul_types::Category::Audio => Self::Audio,
            haul_types::Category::Archives => Self::Archives,
            haul_types::Category::Documents => Self::Documents,
            haul_types::Category::Programs => Self::Programs,
            haul_types::Category::Other => Self::Other,
        }
    }

    pub(super) fn label(self) -> String {
        match self {
            Self::Video => tr!("Video"),
            Self::Audio => tr!("Audio"),
            Self::Archives => tr!("Archives"),
            Self::Documents => tr!("Documents"),
            Self::Programs => tr!("Programs"),
            Self::Other => tr!("Other"),
        }
    }

    pub(super) fn key(self) -> &'static str {
        match self {
            Self::Video => "cat:video",
            Self::Audio => "cat:audio",
            Self::Archives => "cat:archives",
            Self::Documents => "cat:documents",
            Self::Programs => "cat:programs",
            Self::Other => "cat:other",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn by_extension() {
        assert_eq!(Category::of("ubuntu-26.04-desktop-amd64.iso"), Category::Programs);
        assert_eq!(Category::of("climate.tar.zst"), Category::Archives);
        assert_eq!(Category::of("Talk.MP4"), Category::Video);
        assert_eq!(Category::of("https://x.org/a.pdf?sig=1"), Category::Documents);
        assert_eq!(Category::of("README"), Category::Other);
        for name in ["big.7z.001", "set.z01", "show.part2.rar"] {
            assert_eq!(Category::of(name), Category::Archives, "{name}");
        }
    }
}
