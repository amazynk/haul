//! The default download folder must exist and never be the working directory (a tmpfs in a
//! Flatpak, where finished files would vanish on exit). No other folder may depend on the
//! working directory either: it's wherever Haul happened to be started.

use std::{
    fs,
    path::{Component, Path, PathBuf},
};

/// `dir` as a folder that doesn't depend on where Haul was started. A leading `~` is the home
/// folder (people type `~/Videos` into the folder fields), and any other relative folder sits
/// inside `base`.
pub(crate) fn rooted(dir: &Path, base: &Path, home: Option<&Path>) -> PathBuf {
    let mut parts = dir.components();
    if let (Some(home), Some(Component::Normal(first))) = (home, parts.next())
        && first == "~"
    {
        let rest = parts.as_path();
        return if rest.as_os_str().is_empty() { home.to_owned() } else { home.join(rest) };
    }
    if dir.is_absolute() { dir.to_owned() } else { base.join(dir) }
}

/// `dir`, created if missing. A relative one becomes `~/Downloads/Haul`; one that can't be
/// created gives way to the home folder.
pub(crate) fn usable(dir: &Path, home: Option<&Path>) -> PathBuf {
    let wanted = match home {
        Some(home) if !dir.is_absolute() => home.join("Downloads").join("Haul"),
        _ => dir.to_owned(),
    };
    match fs::create_dir_all(&wanted) {
        Ok(()) => wanted,
        Err(e) => {
            let fallback = home.map_or(wanted.clone(), Path::to_owned);
            tracing::warn!(error = %e, dir = %wanted.display(), to = %fallback.display(), "can't create the download folder");
            fallback
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_missing_and_never_uses_the_working_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir(&home).unwrap();
        let missing = tmp.path().join("Downloads/Haul");
        assert_eq!(usable(&missing, Some(&home)), missing);
        assert!(missing.is_dir());
        assert_eq!(usable(Path::new("."), Some(&home)), home.join("Downloads/Haul"));
        assert!(home.join("Downloads/Haul").is_dir());
        let file = tmp.path().join("file");
        fs::write(&file, "").unwrap();
        assert_eq!(usable(&file.join("sub"), Some(&home)), home, "can't create under a file");
    }

    #[test]
    fn no_folder_depends_on_the_working_directory() {
        let (base, home) = (std::env::temp_dir().join("dl"), std::env::temp_dir().join("me"));
        let rooted = |dir: &str| rooted(Path::new(dir), &base, Some(&home));
        assert_eq!(rooted("~"), home);
        assert_eq!(rooted("~/Videos"), home.join("Videos"));
        assert_eq!(rooted("Video"), base.join("Video"));
        assert_eq!(rooted("./Video"), base.join("./Video"));
        assert_eq!(rooted("~user/Videos"), base.join("~user/Videos"), "only a bare ~ is home");
        let absolute = std::env::temp_dir().join("elsewhere");
        assert_eq!(super::rooted(&absolute, &base, Some(&home)), absolute);
        assert_eq!(super::rooted(Path::new("~/Videos"), &base, None), base.join("~/Videos"));
    }
}
