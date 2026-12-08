//! Reads download lists exported by other download managers and turns them into paused
//! [`AddRequest`]s. Sources are only read, never changed; [`preview`] lists what was found so the
//! user can pick what to add.

#![forbid(unsafe_code)]

mod aria2;
mod crawljob;
mod decode;
mod dwnldata;
mod fdm;
mod fdm_db;
mod idm;
mod list;
mod preview;
mod reg;

use std::{
    collections::HashSet,
    ffi::OsStr,
    path::{Path, PathBuf},
};

use haul_ipc::AddRequest;

pub use crate::preview::{Apply, Entry, Preview, preview};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// Internet Download Manager: an `.ef2` export, a `.reg` export of its registry key or its
    /// `DwnlData` folder.
    Idm,
    /// Free Download Manager: a CSV export or its `db.sqlite`.
    Fdm,
    /// aria2 input file or `--save-session` file (also Motrix).
    Aria2,
    /// Folder-watch `.crawljob` job, properties or JSON.
    Crawljob,
    /// One URL per line.
    UrlList,
}

impl Format {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idm => "IDM export",
            Self::Fdm => "Free Download Manager list",
            Self::Aria2 => "aria2 input/session",
            Self::Crawljob => "JDownloader crawljob",
            Self::UrlList => "URL list",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Import {
    pub format: Format,
    /// De-duplicated by URL, paused.
    pub requests: Vec<AddRequest>,
    /// Entries without a usable URL.
    pub skipped: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("reading the file: {0}")]
    Io(#[from] std::io::Error),
    #[error("no downloads found")]
    Empty,
    #[error("not a text file")]
    Binary,
    #[error("malformed crawljob JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("reading the database: {0}")]
    Database(#[from] rusqlite::Error),
}

/// Reads an export file, FDM's `db.sqlite`, a `.reg` export of IDM's registry key, or IDM's
/// `DwnlData` folder.
pub fn read_file(path: &Path) -> Result<Import, Error> {
    if path.is_dir() {
        let mut out = Collector::default();
        dwnldata::read(path, &mut out)?;
        return out.finish(Format::Idm);
    }
    let bytes = std::fs::read(path)?;
    if bytes.starts_with(fdm_db::MAGIC) {
        let mut out = Collector::default();
        fdm_db::read(path, &mut out)?;
        return out.finish(Format::Fdm);
    }
    let text = decode::text(&bytes)?;
    parse(&text, path.file_name().and_then(OsStr::to_str))
}

/// `file_name` helps detection by its extension.
pub fn parse(text: &str, file_name: Option<&str>) -> Result<Import, Error> {
    let text = strip_bom(text);
    let format = detect(text, file_name);
    let mut out = Collector::default();
    if format == Format::Idm && reg::is_reg(text) {
        reg::parse(text, &mut out);
        return out.finish(format);
    }
    match format {
        Format::Idm => idm::parse(text, &mut out),
        Format::Fdm => fdm::parse(text, &mut out),
        Format::Aria2 => aria2::parse(text, &mut out),
        Format::Crawljob => crawljob::parse(text, &mut out)?,
        Format::UrlList => list::parse(text, &mut out),
    }
    out.finish(format)
}

/// By the file extension when it is distinctive, else by content.
pub fn detect(text: &str, file_name: Option<&str>) -> Format {
    let extension = file_name
        .and_then(|name| Path::new(name).extension())
        .and_then(OsStr::to_str)
        .map(str::to_ascii_lowercase);
    match extension.as_deref() {
        Some("ef2" | "reg") => Format::Idm,
        Some("crawljob") => Format::Crawljob,
        Some("aria2" | "session") => Format::Aria2,
        Some("csv") => Format::Fdm,
        _ => sniff(strip_bom(text)),
    }
}

fn sniff(text: &str) -> Format {
    if reg::is_reg(text) {
        return Format::Idm;
    }
    if text.trim_start().starts_with(['[', '{']) {
        return Format::Crawljob;
    }
    let trimmed = || text.lines().map(str::trim);
    if trimmed().any(|l| l == "<") && trimmed().any(|l| l == ">") {
        return Format::Idm;
    }
    if text.lines().any(|l| aria2::option(l).is_some()) {
        return Format::Aria2;
    }
    if trimmed().any(|l| l.get(..5).is_some_and(|key| key.eq_ignore_ascii_case("text="))) {
        return Format::Crawljob;
    }
    if trimmed().find(|l| !l.is_empty()).is_some_and(fdm::is_header) {
        return Format::Fdm;
    }
    Format::UrlList
}

fn strip_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

#[derive(Debug, Default)]
struct Collector {
    requests: Vec<AddRequest>,
    seen: HashSet<String>,
    skipped: usize,
}

impl Collector {
    fn add(&mut self, url: &str, dir: Option<&str>, name: Option<&str>, headers: Vec<(String, String)>) {
        self.push(AddRequest {
            url: url.trim().to_owned(),
            dir: non_empty(dir).map(PathBuf::from),
            headers,
            name: non_empty(name).map(str::to_owned),
            ..AddRequest::default()
        });
    }

    /// Adds `request` paused, if its URL is usable and new; mirrors that aren't are dropped.
    fn push(&mut self, mut request: AddRequest) {
        if !is_supported(&request.url) {
            self.skipped += 1;
            return;
        }
        if !self.seen.insert(request.url.clone()) {
            return;
        }
        let mut mirrors = HashSet::new();
        request.mirrors.retain(|m| is_mirror(m) && *m != request.url && mirrors.insert(m.clone()));
        request.paused = true;
        self.requests.push(request);
    }

    /// Adds every URL found in free text; the whole text counts as one skip if there are none.
    /// `name` only applies when there is a single URL.
    fn add_text(&mut self, text: &str, dir: Option<&str>, name: Option<&str>, headers: &[(String, String)]) {
        let urls: Vec<&str> = text.split_whitespace().filter(|t| is_supported(t)).collect();
        if urls.is_empty() {
            self.skip();
        }
        let name = if urls.len() == 1 { name } else { None };
        for url in urls {
            self.add(url, dir, name, headers.to_vec());
        }
    }

    fn skip(&mut self) {
        self.skipped += 1;
    }

    fn finish(self, format: Format) -> Result<Import, Error> {
        if self.requests.is_empty() {
            return Err(Error::Empty);
        }
        Ok(Import { format, requests: self.requests, skipped: self.skipped })
    }
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|v| !v.is_empty())
}

/// Another URL of a file: magnets can't be one.
fn is_mirror(url: &str) -> bool {
    is_supported(url) && !url.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("magnet:"))
}

fn is_supported(url: &str) -> bool {
    if url.is_empty() || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let Some((scheme, rest)) = url.split_once(':') else {
        return false;
    };
    match scheme.to_ascii_lowercase().as_str() {
        "magnet" => rest.len() > 1 && rest.starts_with('?'),
        "http" | "https" | "ftp" | "ftps" => {
            rest.strip_prefix("//").is_some_and(|host| !host.is_empty() && !host.starts_with('/'))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn supported_schemes() {
        assert!(is_supported("https://example.com/a.zip"));
        assert!(is_supported("FTP://example.com/a"));
        assert!(is_supported("magnet:?xt=urn:btih:abc"));
        assert!(!is_supported("file:///etc/passwd"));
        assert!(!is_supported("https:///nohost"));
        assert!(!is_supported("javascript:alert(1)"));
        assert!(!is_supported("not a url"));
    }

    #[test]
    fn duplicates_are_dropped_and_junk_is_counted() {
        let import = parse("https://a.example/1\nhttps://a.example/1\nmailto:x@y\n", None).unwrap();
        assert_eq!(import.format, Format::UrlList);
        assert_eq!(import.requests.len(), 1);
        assert_eq!(import.skipped, 1);
        assert!(import.requests[0].paused);
    }

    #[test]
    fn nothing_importable_is_empty() {
        assert!(matches!(parse("# only a comment\n\n", None), Err(Error::Empty)));
    }

    #[test]
    fn detect_by_extension() {
        assert_eq!(detect("", Some("list.EF2")), Format::Idm);
        assert_eq!(detect("", Some("a.crawljob")), Format::Crawljob);
        assert_eq!(detect("", Some("aria2.session")), Format::Aria2);
        assert_eq!(detect("", Some("export.csv")), Format::Fdm);
        assert_eq!(detect("", Some("idm.REG")), Format::Idm);
    }

    #[test]
    fn detect_by_content() {
        assert_eq!(detect("<\nhttps://a.example/x\n>\n", Some("x.txt")), Format::Idm);
        assert_eq!(detect("https://a.example/x\n  dir=/tmp\n", Some("in.txt")), Format::Aria2);
        assert_eq!(detect("[{\"text\":\"https://a.example\"}]", None), Format::Crawljob);
        assert_eq!(detect("text=https://a.example\n", None), Format::Crawljob);
        assert_eq!(detect("\u{feff}Name,URL\nx,https://a.example\n", None), Format::Fdm);
        assert_eq!(detect("https://a.example/x\n", Some("urls.txt")), Format::UrlList);
        assert_eq!(detect("Windows Registry Editor Version 5.00\r\n", Some("x.txt")), Format::Idm);
    }

    fn write_temp(name: &str, bytes: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::File::create(&path).unwrap().write_all(bytes).unwrap();
        (dir, path)
    }

    #[test]
    fn read_file_utf16_le_ef2() {
        let text = "<\r\nhttps://a.example/ü.zip\r\nreferer: https://a.example/\r\n>\r\n";
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        let (_dir, path) = write_temp("export.ef2", &bytes);
        let import = read_file(&path).unwrap();
        assert_eq!(import.format, Format::Idm);
        assert_eq!(import.requests[0].url, "https://a.example/ü.zip");
        assert_eq!(import.requests[0].headers, [("Referer".to_owned(), "https://a.example/".to_owned())]);
    }

    #[test]
    fn read_file_utf16_be_list() {
        let mut bytes = vec![0xFE, 0xFF];
        bytes.extend("https://a.example/1\n".encode_utf16().flat_map(u16::to_be_bytes));
        let (_dir, path) = write_temp("urls.txt", &bytes);
        assert_eq!(read_file(&path).unwrap().requests[0].url, "https://a.example/1");
    }

    #[test]
    fn read_file_utf8_bom() {
        let (_dir, path) = write_temp("urls.txt", b"\xEF\xBB\xBFhttps://a.example/1\n");
        let import = read_file(&path).unwrap();
        assert_eq!(import.format, Format::UrlList);
        assert_eq!(import.requests[0].url, "https://a.example/1");
    }

    #[test]
    fn read_file_rejects_binary() {
        let (_dir, path) = write_temp("x.aria2", b"\x00\x01\x00\x00\x00\x00\x00\x10");
        assert!(matches!(read_file(&path), Err(Error::Binary)));
    }

    #[test]
    fn read_file_missing_is_io() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(read_file(&dir.path().join("none.txt")), Err(Error::Io(_))));
    }
}
