use std::{
    fs, io,
    path::{Path, PathBuf},
};

use haul_types::Category;

/// Moves a finished file into a subfolder named after its category, beside where it is, and
/// returns its new path. A file already in such a folder stays put.
pub(crate) fn sort(path: &Path) -> io::Result<PathBuf> {
    sort_as(path, None)
}

/// Like [`sort`], with the category taken from `like` (e.g. a torrent folder's largest file).
pub(crate) fn sort_as(path: &Path, like: Option<&str>) -> io::Result<PathBuf> {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else { return Ok(path.to_owned()) };
    let label = Category::of(&like.map_or_else(|| name.to_string_lossy(), Into::into)).label();
    if dir.file_name().is_some_and(|d| d == label) {
        return Ok(path.to_owned());
    }
    move_into(path, &dir.join(label))
}

/// Across volumes, finish copying in the target directory before publishing a name there.
pub(crate) fn move_into(path: &Path, dir: &Path) -> io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let name = path.file_name().ok_or_else(|| io::Error::other("no file name"))?;
    let dest = dir.join(name);
    match haul_engine::move_to_free_name(path, &dest) {
        Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
            let copy = tempfile::NamedTempFile::new_in(dir)?;
            fs::copy(path, copy.path())?;
            copy.as_file().sync_all()?;
            let moved = haul_engine::move_to_free_name(copy.path(), &dest)?;
            fs::remove_file(path)?;
            Ok(moved)
        }
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorts_into_category_folders() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| {
            let p = dir.path().join(name);
            fs::write(&p, name).unwrap();
            p
        };
        assert_eq!(sort(&file("a.iso")).unwrap(), dir.path().join("Programs/a.iso"));
        assert_eq!(sort(&file("a.iso")).unwrap(), dir.path().join("Programs/a (1).iso"));
        assert_eq!(sort(&file("notes")).unwrap(), dir.path().join("Other/notes"));
        let sorted = dir.path().join("Programs/a.iso");
        assert_eq!(sort(&sorted).unwrap(), sorted, "already sorted");
        assert_eq!(fs::read_to_string(&sorted).unwrap(), "a.iso");
    }
}
