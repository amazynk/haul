//! Which finished files are archives worth offering to unpack, and split sets: which volumes
//! belong together, which one opens the set, and whether every volume is there.

/// Archive types offered for unpacking. Disk images, installers and packages (`.iso`, `.dmg`,
/// `.deb`, `.exe`) are left alone: people usually want those as they are.
const EXTENSIONS: &[&str] = &[
    "zip", "7z", "rar", "tar", "tgz", "tbz", "tbz2", "txz", "tzst", "tlz", "taz", "gz", "xz", "bz2", "zst",
    "lz4", "lz", "lzma", "z", "cab", "lzh", "lha", "arj", "arc", "zoo", "ace", "cpio", "xar", "wim", "sit",
    "zpaq",
];

/// Whether `name` looks like an archive Haul offers to unpack (also `x.7z.001` and the like).
pub fn is_archive(name: &str) -> bool {
    volume(name).is_some() || plain(name)
}

fn plain(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(stem, ext)| !stem.is_empty() && known(ext))
}

fn known(ext: &str) -> bool {
    EXTENSIONS.iter().any(|e| e.eq_ignore_ascii_case(ext))
}

/// How a set's volumes are named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    /// `x.7z.001`, `x.7z.002` …
    Numbered,
    /// `x.z01`, `x.z02` … and last `x.zip`.
    Zip,
    /// `x.part1.rar`, `x.part2.rar` … (or `part01`).
    RarParts,
    /// `x.rar` first, then `x.r00`, `x.r01` …
    RarOld,
}

/// One volume of a (possible) split set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    /// Names the set, the same for all its volumes (lower case, without the volume part).
    pub set: String,
    pub style: Style,
    /// Order in the set: `.001` is 1, `.z01` is 1 and `.zip` comes after every `.zNN`, `.part1.rar`
    /// is 1, `.rar` is 0 and `.r00` is 1.
    pub index: u32,
}

/// The volume `name` would be, if it's named like one. A lone `x.zip` or `x.rar` is named like
/// the volume that ends or starts a set; whether it's in one depends on its neighbours.
pub fn volume(name: &str) -> Option<Volume> {
    let lower = name.to_ascii_lowercase();
    let (stem, ext) = lower.rsplit_once('.').filter(|(stem, _)| !stem.is_empty())?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let make = |set: &str, style, index| Some(Volume { set: format!("{set}#{style:?}"), style, index });
    if ext.len() == 3 && digits(ext) {
        let inner = stem.rsplit_once('.').map(|(_, e)| e)?;
        return if known(inner) { make(stem, Style::Numbered, ext.parse().ok()?) } else { None };
    }
    if ext == "zip" {
        return make(stem, Style::Zip, u32::MAX);
    }
    if let Some(n) = ext.strip_prefix('z').filter(|n| n.len() >= 2 && digits(n)) {
        return make(stem, Style::Zip, n.parse().ok()?);
    }
    if ext == "rar" {
        if let Some((base, part)) = stem.rsplit_once('.')
            && let Some(n) = part.strip_prefix("part").filter(|n| digits(n))
        {
            return make(base, Style::RarParts, n.parse().ok()?);
        }
        return make(stem, Style::RarOld, 0);
    }
    if let Some(n) = ext.strip_prefix('r').filter(|n| n.len() == 2 && digits(n)) {
        return make(stem, Style::RarOld, n.parse::<u32>().ok()? + 1);
    }
    None
}

/// Whether an archive can be unpacked now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readiness {
    /// Not an archive.
    NotArchive,
    /// Ready; unpack starting from this file name (the set's first volume, or the file itself).
    Ready(String),
    /// Part of a split set that isn't complete yet; this many volumes are known to be missing
    /// or unfinished (0 when only the end of the set is unknown).
    Waiting(usize),
}

/// Whether `name` can be unpacked, given the files around it: every file in the same folder
/// that Haul knows of or that's on disk, with whether it's finished.
pub fn readiness(name: &str, neighbours: &[(String, bool)]) -> Readiness {
    let Some(this) = volume(name) else {
        return if plain(name) { Readiness::Ready(name.to_owned()) } else { Readiness::NotArchive };
    };
    let mut members: Vec<(Volume, &str, bool)> = neighbours
        .iter()
        .filter_map(|(n, done)| volume(n).filter(|v| v.set == this.set).map(|v| (v, n.as_str(), *done)))
        .collect();
    if !members.iter().any(|(_, n, _)| n.eq_ignore_ascii_case(name)) {
        members.push((this.clone(), name, true));
    }
    members.sort_by_key(|(v, _, _)| v.index);
    members.dedup_by_key(|(v, _, _)| v.index);
    // A lone .zip or .rar is just an archive.
    if members.len() == 1 && matches!(this.style, Style::Zip | Style::RarOld) {
        return Readiness::Ready(name.to_owned());
    }
    let unfinished = members.iter().filter(|(_, _, done)| !done).count();
    let first = match this.style {
        Style::RarOld => 0,
        _ => 1,
    };
    let last = members.iter().map(|(v, _, _)| v.index).filter(|&i| i != u32::MAX).max().unwrap_or(first);
    let missing = (first..=last).filter(|i| !members.iter().any(|(v, _, _)| v.index == *i)).count();
    let end_known = this.style != Style::Zip || members.iter().any(|(v, _, _)| v.index == u32::MAX);
    if unfinished + missing > 0 || !end_known {
        return Readiness::Waiting(unfinished + missing);
    }
    let opener = match this.style {
        // baler opens a zip set from any volume; the .zip carries the central directory.
        Style::Zip => members.iter().find(|(v, _, _)| v.index == u32::MAX),
        _ => members.iter().find(|(v, _, _)| v.index == first),
    };
    opener.map_or(Readiness::Waiting(1), |(_, n, _)| Readiness::Ready((*n).to_owned()))
}

/// The other volumes of the set `name` belongs to among `names` (for deleting a set after it
/// was unpacked); just `name` when it isn't in a set.
pub fn set_members<'a>(name: &str, names: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let Some(this) = volume(name) else { return vec![name.to_owned()] };
    let mut out: Vec<String> = names
        .into_iter()
        .filter(|n| volume(n).is_some_and(|v| v.set == this.set))
        .map(str::to_owned)
        .collect();
    if !out.iter().any(|n| n == name) {
        out.push(name.to_owned());
    }
    out.sort();
    out
}

/// Folders deeper than this inside a download aren't looked in.
const DEEPEST: usize = 8;
/// Files looked at inside one download, at most.
const MOST_FILES: usize = 20_000;

/// The archives to unpack in a finished download that's a file or a folder (a torrent): each
/// plain archive and each complete split set's opening volume, sorted. Incomplete sets are
/// left out; symbolic links aren't followed.
pub fn archives_in(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let mut budget = MOST_FILES;
    if root.is_file() {
        let name = root.file_name().map_or_default(|n| n.to_string_lossy().into_owned());
        if let Readiness::Ready(_) = readiness(&name, &[(name.clone(), true)]) {
            out.push(root.to_path_buf());
        }
    } else {
        walk(root, 0, &mut budget, &mut out);
    }
    out.sort();
    out
}

fn walk(dir: &std::path::Path, depth: usize, budget: &mut usize, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut names = Vec::new();
    let mut dirs = Vec::new();
    for entry in entries.flatten() {
        if *budget == 0 {
            break;
        }
        *budget -= 1;
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() {
            dirs.push(entry.path());
        } else if kind.is_file() {
            names.push((entry.file_name().to_string_lossy().into_owned(), true));
        }
    }
    let mut openers: Vec<String> = names
        .iter()
        .filter_map(|(n, _)| match readiness(n, &names) {
            Readiness::Ready(opener) => Some(opener),
            _ => None,
        })
        .collect();
    openers.sort();
    openers.dedup();
    out.extend(openers.into_iter().map(|n| dir.join(n)));
    if depth < DEEPEST {
        for d in dirs {
            walk(&d, depth + 1, budget, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archives_in_a_folder() {
        let dir = tempfile::tempdir().unwrap();
        let touch = |p: &str| {
            let path = dir.path().join(p);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"").unwrap();
        };
        for p in [
            "Show/s01.part1.rar",
            "Show/s01.part2.rar",
            "Show/Extras/notes.zip",
            "Show/cover.jpg",
            "Show/broken.7z.001",
            "Show/broken.7z.003",
            "Show/sample.mkv",
            "data.tar.gz",
        ] {
            touch(p);
        }
        let found: Vec<String> = archives_in(dir.path())
            .iter()
            .map(|p| p.strip_prefix(dir.path()).unwrap().to_string_lossy().replace('\\', "/"))
            .collect();
        assert_eq!(found, ["Show/Extras/notes.zip", "Show/s01.part1.rar", "data.tar.gz"]);
        assert_eq!(archives_in(&dir.path().join("data.tar.gz")), [dir.path().join("data.tar.gz")]);
        assert_eq!(archives_in(&dir.path().join("Show/sample.mkv")), Vec::<std::path::PathBuf>::new());
    }

    fn done(names: &[&str]) -> Vec<(String, bool)> {
        names.iter().map(|n| ((*n).to_owned(), true)).collect()
    }

    #[test]
    fn archives() {
        for name in
            ["a.zip", "A.TAR.GZ", "b.7z", "c.rar", "d.tgz", "e.tar.zst", "f.7z.001", "g.part2.rar", "h.z01"]
        {
            assert!(is_archive(name), "{name}");
        }
        for name in ["a.iso", "b.exe", "c.mkv", "d.mkv.001", "noext", ".zip", "e.deb", "f.r0"] {
            assert!(!is_archive(name), "{name}");
        }
    }

    #[test]
    fn volumes() {
        let v = |n| volume(n).map(|v| (v.style, v.index));
        assert_eq!(v("x.7z.003"), Some((Style::Numbered, 3)));
        assert_eq!(v("x.Z02"), Some((Style::Zip, 2)));
        assert_eq!(v("x.zip"), Some((Style::Zip, u32::MAX)));
        assert_eq!(v("x.part01.rar"), Some((Style::RarParts, 1)));
        assert_eq!(v("x.rar"), Some((Style::RarOld, 0)));
        assert_eq!(v("x.r00"), Some((Style::RarOld, 1)));
        assert_eq!(v("x.tar.gz"), None);
        assert_eq!(volume("x.part1.rar").unwrap().set, volume("X.PART2.RAR").unwrap().set);
        assert_ne!(volume("x.part1.rar").unwrap().set, volume("x.rar").unwrap().set);
    }

    #[test]
    fn single_archives_are_ready() {
        assert_eq!(readiness("a.zip", &[]), Readiness::Ready("a.zip".into()));
        assert_eq!(readiness("a.rar", &done(&["b.rar"])), Readiness::Ready("a.rar".into()));
        assert_eq!(readiness("a.tar.gz", &[]), Readiness::Ready("a.tar.gz".into()));
        assert_eq!(readiness("a.mp4", &[]), Readiness::NotArchive);
    }

    #[test]
    fn sets_wait_for_every_volume() {
        let mut n = done(&["x.7z.001", "x.7z.003"]);
        assert_eq!(readiness("x.7z.003", &n), Readiness::Waiting(1), "002 missing");
        n.push(("x.7z.002".into(), false));
        assert_eq!(readiness("x.7z.003", &n), Readiness::Waiting(1), "002 unfinished");
        n.last_mut().unwrap().1 = true;
        assert_eq!(readiness("x.7z.003", &n), Readiness::Ready("x.7z.001".into()));

        let zips = done(&["x.z01", "x.z02"]);
        assert_eq!(readiness("x.z02", &zips), Readiness::Waiting(0), "the .zip ends the set");
        let zips = done(&["x.z01", "x.z02", "x.zip"]);
        assert_eq!(readiness("x.zip", &zips), Readiness::Ready("x.zip".into()));

        let parts = done(&["x.part1.rar", "x.part2.rar"]);
        assert_eq!(readiness("x.part2.rar", &parts), Readiness::Ready("x.part1.rar".into()));
        assert_eq!(readiness("x.part2.rar", &done(&["x.part2.rar"])), Readiness::Waiting(1));

        let old = done(&["x.rar", "x.r00", "x.r01"]);
        assert_eq!(readiness("x.r01", &old), Readiness::Ready("x.rar".into()));
        assert_eq!(readiness("x.r01", &done(&["x.r00", "x.r01"])), Readiness::Waiting(1));
    }

    #[test]
    fn members_of_a_set() {
        let names = ["x.7z.001", "x.7z.002", "y.7z.001", "x.txt"];
        assert_eq!(set_members("x.7z.002", names), ["x.7z.001", "x.7z.002"]);
        assert_eq!(set_members("a.tar.gz", names), ["a.tar.gz"]);
    }
}
