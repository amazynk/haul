//! Clipboard watching, off unless turned on in Settings: copied download links are offered,
//! never downloaded by themselves. Text a password manager marks as secret isn't read, and
//! clipboard contents are never logged.

#[cfg(all(unix, not(target_vendor = "apple")))]
#[path = "clipboard/linux.rs"]
mod platform;
#[cfg(target_vendor = "apple")]
#[path = "clipboard/macos.rs"]
mod platform;
#[cfg(windows)]
#[path = "clipboard/windows.rs"]
mod platform;

use std::{
    hash::{BuildHasher, RandomState},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

const POLL: Duration = Duration::from_secs(1);
/// Longer clipboard text isn't a list of links someone means to download.
const LIMIT: usize = 64 << 10;
/// At most this many links from one copy.
const MAX_LINKS: usize = 50;

/// File types offered unless Settings says otherwise.
pub(crate) const DEFAULT_TYPES: &str = "7z apk appimage avi bz2 deb dmg epub exe flac gz img iso m4a mkv mov mp3 mp4 msi \
                                        ogg pdf rar rpm tar tgz torrent wav webm xz zip zst";

/// What the clipboard holds now.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Read {
    /// The same as last time, empty or not text; platforms that can tell cheaply say so.
    Unchanged,
    /// Marked secret by a password manager: not read.
    Concealed,
    Text(String),
}

/// Stops watching when dropped.
#[derive(Debug)]
pub(crate) struct Watch {
    stop: Arc<AtomicBool>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Calls `found` (on the watching thread) with the links of each new copy that has any.
/// What the clipboard holds when watching starts isn't offered.
pub(crate) fn watch(types: Vec<String>, found: impl Fn(Vec<String>) + Send + 'static) -> Watch {
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = Arc::clone(&stop);
    let spawned = thread::Builder::new().name("haul-clipboard".into()).spawn(move || {
        let mut reader = platform::Reader::new();
        // A hash, so the text itself isn't kept around.
        let hasher = RandomState::new();
        let mut last = None;
        let mut first = true;
        while !stopped.load(Ordering::Relaxed) {
            match reader.read() {
                Read::Text(text) => {
                    let hash = hasher.hash_one(&text);
                    if last != Some(hash) && !first {
                        let links = links(&text, &types);
                        if !links.is_empty() {
                            found(links);
                        }
                    }
                    last = Some(hash);
                }
                Read::Concealed => last = None,
                Read::Unchanged => {}
            }
            first = false;
            thread::sleep(POLL);
        }
    });
    if let Err(e) = spawned {
        tracing::warn!(error = %e, "can't watch the clipboard");
    }
    Watch { stop }
}

/// File types from Settings' text: "zip, .iso mp4" → `["zip", "iso", "mp4"]`.
pub(crate) fn parse_types(text: &str) -> Vec<String> {
    text.split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        .map(|t| t.trim_start_matches('.').to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect()
}

/// Web, FTP and magnet links in copied text; web and FTP ones only with one of `types` as their
/// file's extension, unless `types` is empty.
pub(crate) fn links(text: &str, types: &[String]) -> Vec<String> {
    if text.len() > LIMIT {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        let word = word.trim_matches(|c: char| matches!(c, '"' | '\'' | '<' | '>' | '(' | ')' | '[' | ']'));
        let Ok(url) = url::Url::parse(word) else { continue };
        let wanted = match url.scheme() {
            "magnet" => url.query().is_some_and(|q| q.contains("xt=urn:")),
            "http" | "https" | "ftp" | "ftps" | "sftp" => url.host().is_some() && wanted_type(&url, types),
            _ => false,
        };
        if wanted && !out.iter().any(|o| o == word) {
            out.push(word.to_owned());
            if out.len() == MAX_LINKS {
                break;
            }
        }
    }
    out
}

fn wanted_type(url: &url::Url, types: &[String]) -> bool {
    if types.is_empty() {
        return true;
    }
    let name = url.path_segments().and_then(|mut s| s.next_back()).unwrap_or_default();
    let Some((_, ext)) = name.rsplit_once('.') else { return false };
    types.iter().any(|t| t.eq_ignore_ascii_case(ext))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_download_links_of_wanted_types() {
        let types = parse_types(DEFAULT_TYPES);
        let text = "see https://example.org/page and <https://example.org/a/file.ISO>\n\
                    ftp://mirror.example.org/pub/x.tar.gz 'magnet:?xt=urn:btih:abc&dn=x'\n\
                    https://example.org/a/file.ISO mailto:a@b.c magnet:?dn=nothing";
        assert_eq!(
            links(text, &types),
            [
                "https://example.org/a/file.ISO",
                "ftp://mirror.example.org/pub/x.tar.gz",
                "magnet:?xt=urn:btih:abc&dn=x"
            ]
        );
        assert_eq!(links("https://example.org/page", &[]), ["https://example.org/page"]);
        assert_eq!(links("just words", &types), Vec::<String>::new());
        assert_eq!(links(&"https://example.org/a.zip ".repeat(LIMIT / 20), &types), Vec::<String>::new());
    }

    #[test]
    fn parses_type_lists() {
        assert_eq!(parse_types(" zip, .ISO;mp4\n"), ["zip", "iso", "mp4"]);
        assert_eq!(parse_types(" "), Vec::<String>::new());
        assert!(parse_types(DEFAULT_TYPES).contains(&"torrent".to_owned()));
    }
}
