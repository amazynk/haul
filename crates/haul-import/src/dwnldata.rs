use std::{fs, io, path::Path};

use haul_ipc::AddRequest;

use crate::{Collector, decode, is_supported};

/// Text files bigger than this are segment data, not logs.
const MAX_TEXT: u64 = 1 << 20;

/// IDM's `DwnlData` folder (`%APPDATA%\IDM\DwnlData`): one folder per unfinished download,
/// usually `<file name>_<number>`, holding the partial data and a log naming the URL. Only the
/// URLs are imported; IDM's partial files aren't resumed.
pub(super) fn read(root: &Path, out: &mut Collector) -> io::Result<()> {
    let mut dirs = Vec::new();
    collect(root, 0, &mut dirs)?;
    dirs.sort();
    for dir in dirs {
        add(&dir, out);
    }
    Ok(())
}

/// Folders that hold files, at most three levels down (the root, a per-user folder, a download).
fn collect(dir: &Path, depth: u32, found: &mut Vec<std::path::PathBuf>) -> io::Result<()> {
    let mut has_files = false;
    for entry in fs::read_dir(dir)?.flatten() {
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() && depth < 2 {
            collect(&entry.path(), depth + 1, found)?;
        } else if kind.is_file() {
            has_files = true;
        }
    }
    if has_files && depth > 0 {
        found.push(dir.to_owned());
    }
    Ok(())
}

fn add(dir: &Path, out: &mut Collector) {
    let mut files: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.metadata().is_ok_and(|m| m.is_file() && m.len() <= MAX_TEXT))
        .map(|e| e.path())
        .collect();
    files.sort();
    let mut log = Log::default();
    for file in files {
        if let Ok(text) = fs::read(&file).map_err(drop).and_then(|b| decode::text(&b).map_err(drop)) {
            log.scan(&text);
        }
    }
    let Some(url) = log.url.or(log.other) else {
        out.skip();
        return;
    };
    let headers = log.referer.map_or_default(|r| vec![("Referer".to_owned(), r)]);
    out.push(AddRequest { url, name: folder_name(dir), headers, ..AddRequest::default() });
}

#[derive(Debug, Default)]
struct Log {
    /// From a line labelled as the URL.
    url: Option<String>,
    referer: Option<String>,
    /// The first URL anywhere else.
    other: Option<String>,
}

impl Log {
    fn scan(&mut self, text: &str) {
        for line in text.lines() {
            let label = line.split_once([':', '=']).map(|(k, _)| k.trim().to_ascii_lowercase());
            let Some(url) = line.split(|c: char| c.is_whitespace() || c == '"').find_map(url_in) else {
                continue;
            };
            match label.as_deref() {
                Some(l) if l.contains("refer") => {
                    self.referer.get_or_insert(url);
                }
                Some(l) if l.contains("url") || l.contains("address") => {
                    self.url.get_or_insert(url);
                }
                _ => {
                    self.other.get_or_insert(url);
                }
            }
        }
    }
}

/// A URL in a token such as `url=https://…`.
fn url_in(token: &str) -> Option<String> {
    let start = ["https://", "http://", "ftp://"].iter().filter_map(|s| token.find(s)).min()?;
    let url = &token[start..];
    is_supported(url).then(|| url.to_owned())
}

/// `setup.exe_12` → `setup.exe`.
fn folder_name(dir: &Path) -> Option<String> {
    let name = dir.file_name()?.to_str()?;
    let name = match name.rsplit_once('_') {
        Some((base, n)) if !base.is_empty() && !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) => base,
        _ => name,
    };
    Some(name.to_owned())
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use crate::{Format, read_file};

    fn write(path: &Path, bytes: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn idm_dwnldata_folder() {
        let root = tempfile::tempdir().unwrap();
        let user = root.path().join("DwnlData/Me");
        let log = "Download log\r\nAddress: https://cdn.example.com/a/setup.exe\r\nReferer: https://example.com/\r\nSee also https://other.example/\r\n";
        write(&user.join("setup.exe_12/setup.exe_12.log"), log.as_bytes());
        write(&user.join("setup.exe_12/setup.exe.0"), &[0, 1, 2, 3, 0, 0]);
        let utf16: Vec<u8> =
            "\u{feff}url=https://example.org/b.zip\n".encode_utf16().flat_map(u16::to_le_bytes).collect();
        write(&user.join("b.zip_3/b.zip_3.log"), &utf16);
        write(&user.join("noise_4/data.bin"), &[0, 0, 0, 7]);

        let import = read_file(&root.path().join("DwnlData")).unwrap();
        assert_eq!(import.format, Format::Idm);
        assert_eq!(import.skipped, 1);
        let found: Vec<_> = import.requests.iter().map(|r| (r.url.as_str(), r.name.as_deref())).collect();
        assert_eq!(
            found,
            [
                ("https://example.org/b.zip", Some("b.zip")),
                ("https://cdn.example.com/a/setup.exe", Some("setup.exe"))
            ]
        );
        assert_eq!(import.requests[1].headers, [("Referer".to_owned(), "https://example.com/".to_owned())]);
    }

    #[test]
    fn empty_folder_has_nothing() {
        let root = tempfile::tempdir().unwrap();
        assert!(matches!(read_file(root.path()), Err(crate::Error::Empty)));
    }
}
