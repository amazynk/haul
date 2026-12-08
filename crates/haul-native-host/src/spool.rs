//! Downloads handed over while Haul is still starting. The native host writes each message here
//! durably and answers the browser at once; the app picks them up when it is ready. A message
//! applied twice is harmless: the host never adds the same link twice.

use std::{
    fs, io,
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const EXT: &str = "json";
/// Larger files aren't ours.
const MAX: u64 = 2 << 20;

/// The queue beside the app's state, including in portable installations.
pub fn dir() -> io::Result<PathBuf> {
    Ok(haul_platform::paths::Paths::resolve()?.data.join("spool"))
}

/// Stores one browser message; on return it survives a crash or power cut.
pub fn put(dir: &Path, message: &[u8]) -> io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let name = format!("{nanos:024}-{}", std::process::id());
    let temp = dir.join(format!("{name}.tmp"));
    let path = dir.join(format!("{name}.{EXT}"));
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temp)?;
    file.write_all(message)?;
    file.sync_all()?;
    fs::rename(&temp, &path)?;
    #[cfg(unix)]
    fs::File::open(dir)?.sync_all()?;
    Ok(path)
}

/// Takes a message back; false if the app already took it.
pub fn claim(path: &Path) -> io::Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Every waiting message, oldest first. Call [`claim`] on each path once it's applied.
pub fn pending(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
    let mut paths: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == EXT))
        .collect();
    paths.sort();
    paths
        .into_iter()
        .filter_map(|path| {
            let small = fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() <= MAX);
            if !small {
                let _ = fs::remove_file(&path);
                return None;
            }
            fs::read(&path).ok().map(|bytes| (path, bytes))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_pending_claim() {
        let dir = tempfile::tempdir().unwrap();
        let spool = dir.path().join("spool");
        assert_eq!(pending(&spool), Vec::<(PathBuf, Vec<u8>)>::new());
        let a = put(&spool, b"one").unwrap();
        let b = put(&spool, b"two").unwrap();
        fs::write(spool.join("stray.tmp"), b"half").unwrap();
        let got: Vec<_> =
            pending(&spool).into_iter().map(|(p, m)| (p, String::from_utf8(m).unwrap())).collect();
        assert_eq!(got, [(a.clone(), "one".to_owned()), (b.clone(), "two".to_owned())]);
        assert!(claim(&a).unwrap());
        assert!(!claim(&a).unwrap(), "only one side gets it");
        assert_eq!(pending(&spool).len(), 1);
    }
}
