//! Metalink 3 and 4 (RFC 5854): the mirrors and checksums of one or more files.

#![forbid(unsafe_code)]

use haul_types::{Checksum, HashAlgo};
use quick_xml::{
    Reader, XmlVersion,
    events::{BytesStart, Event},
};

/// Content types that mark a Metalink document.
pub const CONTENT_TYPES: [&str; 2] = ["application/metalink4+xml", "application/metalink+xml"];

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Metalink {
    pub files: Vec<File>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct File {
    /// A bare file name; any directories in the document are dropped.
    pub name: String,
    pub size: Option<u64>,
    /// The strongest whole-file hash listed.
    pub checksum: Option<Checksum>,
    /// Most preferred first; only schemes Haul can download.
    pub urls: Vec<String>,
    /// Hashes of consecutive pieces, the strongest set listed.
    pub pieces: Option<Pieces>,
}

/// Piece hashes: piece `i` covers `[i × length, (i + 1) × length)`, the last one possibly shorter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pieces {
    pub length: u64,
    pub hashes: Vec<Checksum>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("not a Metalink document: {0}")]
    Xml(#[from] quick_xml::Error),
    #[error("not a Metalink document")]
    NotMetalink,
}

/// Whether a response looks like a Metalink, by content type or by the URL's file extension.
pub fn is_metalink(content_type: Option<&str>, path: &str) -> bool {
    let media = content_type.and_then(|t| t.split(';').next()).map(|t| t.trim().to_ascii_lowercase());
    media.is_some_and(|m| CONTENT_TYPES.contains(&m.as_str()))
        || [".meta4", ".metalink"].iter().any(|ext| path.to_ascii_lowercase().ends_with(ext))
}

const SCHEMES: [&str; 5] = ["http://", "https://", "ftp://", "ftps://", "sftp://"];

#[derive(Debug, Default)]
struct Builder {
    file: File,
    /// Each URL with its sort key (lower is preferred).
    urls: Vec<(i64, usize, String)>,
    hashes: Vec<Checksum>,
    /// The `<pieces>` being read: length, algorithm and hashes so far.
    pieces: Option<(u64, Option<HashAlgo>, Vec<Checksum>)>,
}

impl Builder {
    fn finish(mut self) -> Option<File> {
        if self.file.name.is_empty() {
            return None;
        }
        self.urls.sort();
        self.file.urls = self.urls.into_iter().map(|(.., u)| u).collect();
        self.file.checksum = self.hashes.into_iter().max_by_key(|c| c.algo.strength());
        Some(self.file)
    }

    fn open_pieces(&mut self, e: &BytesStart<'_>) {
        let length = attr(e, "length").trim().parse().ok().filter(|&l| l > 0);
        self.pieces = length.map(|l| (l, HashAlgo::from_name(&attr(e, "type")), Vec::new()));
    }

    /// Keeps a complete set of piece hashes if it's stronger than any kept so far.
    fn close_pieces(&mut self) {
        let Some((length, Some(algo), hashes)) = self.pieces.take() else { return };
        let stronger =
            self.file.pieces.as_ref().is_none_or(|p| p.hashes[0].algo.strength() < algo.strength());
        if !hashes.is_empty() && stronger {
            self.file.pieces = Some(Pieces { length, hashes });
        }
    }
}

/// What the text inside the current element means.
#[derive(Debug, Clone)]
enum Field {
    Size,
    Hash(Option<HashAlgo>),
    Url { key: i64, skip: bool },
    Other,
}

pub fn parse(xml: &[u8]) -> Result<Metalink, Error> {
    let mut reader = Reader::from_reader(xml);
    reader.config_mut().trim_text(true);
    let mut seen_root = false;
    let mut files = Vec::new();
    let mut file: Option<Builder> = None;
    // Hashes inside `<pieces>` describe pieces, not the file.
    let mut in_pieces = 0_u32;
    let mut field = Field::Other;
    let mut text = String::new();
    loop {
        match reader.read_event()? {
            Event::Start(e) => {
                let name = e.local_name();
                match name.as_ref() {
                    "metalink" => seen_root = true,
                    "file" => {
                        file = Some(Builder {
                            file: File { name: base_name(&attr(&e, "name")), ..File::default() },
                            ..Builder::default()
                        });
                    }
                    "pieces" => {
                        in_pieces += 1;
                        if let Some(b) = file.as_mut() {
                            b.open_pieces(&e);
                        }
                    }
                    "size" => field = Field::Size,
                    "hash" if in_pieces == 0 => field = Field::Hash(HashAlgo::from_name(&attr(&e, "type"))),
                    "url" => field = url_field(&e),
                    _ => field = Field::Other,
                }
                text.clear();
            }
            Event::Text(t) => text.push_str(&t.xml_content(XmlVersion::default())),
            Event::CData(t) => text.push_str(&t.xml_content(XmlVersion::default())),
            Event::GeneralRef(r) => {
                if let Some(c) = r.resolve_char_ref()? {
                    text.push(c);
                } else {
                    let entity = r.xml_content(XmlVersion::default());
                    text.push_str(quick_xml::escape::resolve_predefined_entity(&entity).unwrap_or_default());
                }
            }
            Event::End(e) => {
                let value = text.trim();
                match (e.local_name().as_ref(), file.as_mut()) {
                    ("file", _) => files.extend(file.take().and_then(Builder::finish)),
                    ("pieces", b) => {
                        in_pieces = in_pieces.saturating_sub(1);
                        b.into_iter().for_each(Builder::close_pieces);
                    }
                    ("hash", Some(b)) if in_pieces > 0 => {
                        if let Some((_, Some(algo), hashes)) = b.pieces.as_mut() {
                            match Checksum::new(*algo, value) {
                                Ok(sum) => hashes.push(sum),
                                // One bad hash makes the piece numbering unreliable.
                                Err(_) => b.pieces = None,
                            }
                        }
                    }
                    ("size", Some(b)) => b.file.size = value.parse().ok(),
                    ("hash", Some(b)) if in_pieces == 0 => {
                        if let Field::Hash(Some(algo)) = field {
                            b.hashes.extend(Checksum::new(algo, value).ok());
                        }
                    }
                    ("url", Some(b)) => {
                        if let Field::Url { key, skip: false } = field
                            && SCHEMES.iter().any(|s| value.to_ascii_lowercase().starts_with(s))
                        {
                            let order = b.urls.len();
                            b.urls.push((key, order, value.to_owned()));
                        }
                    }
                    _ => {}
                }
                field = Field::Other;
                text.clear();
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if seen_root { Ok(Metalink { files }) } else { Err(Error::NotMetalink) }
}

/// v4 ranks by `priority` (1 is best); v3 by `preference` (100 is best). Torrent links are skipped.
fn url_field(e: &BytesStart<'_>) -> Field {
    let number = |name| attr(e, name).trim().parse::<i64>().ok();
    let key = number("priority").or_else(|| number("preference").map(|p| 100 - p)).unwrap_or(999_999);
    let skip = attr(e, "type").eq_ignore_ascii_case("bittorrent");
    Field::Url { key, skip }
}

fn attr(e: &BytesStart<'_>, name: &str) -> String {
    e.try_get_attribute(name)
        .ok()
        .flatten()
        .and_then(|a| a.normalized_value(XmlVersion::default()).ok().map(std::borrow::Cow::into_owned))
        .unwrap_or_default()
}

/// The last path component, so a document can't place files outside the download folder.
fn base_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or_default().trim();
    if matches!(base, "." | "..") { String::new() } else { base.to_owned() }
}

#[cfg(test)]
mod tests {
    use super::*;

    const V4: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<metalink xmlns="urn:ietf:params:xml:ns:metalink">
  <published>2009-05-15T12:23:23Z</published>
  <file name="../example.ext">
    <size>14471447</size>
    <identity>Example</identity>
    <hash type="md5">3f2a4b5c6d7e8f901234567890abcdef</hash>
    <hash type="sha-256">f0ad929cd259957e160ea442eb80986b5f01ed5d7c2a9d0f2b7d0b7e2e0f3a1b</hash>
    <pieces length="262144" type="sha-1">
      <hash>aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa</hash>
    </pieces>
    <url location="de" priority="2">ftp://ftp.example.com/example.ext</url>
    <url location="fr" priority="1">http://example.com/example.ext?a=1&amp;b=2</url>
    <metaurl mediatype="torrent" priority="3">http://example.com/example.ext.torrent</metaurl>
  </file>
  <file name="second.iso"><url>https://b.example/second.iso</url></file>
</metalink>"#;

    const V3: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<metalink version="3.0" xmlns="http://www.metalinker.org/">
  <files>
    <file name="a.iso">
      <size>100</size>
      <verification>
        <hash type="sha1">a9993e364706816aba3e25717850c26c9cd0d89d</hash>
        <pieces length="50" type="sha1"><hash piece="0">bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb</hash></pieces>
      </verification>
      <resources>
        <url type="http" preference="10">http://slow.example/a.iso</url>
        <url type="bittorrent" preference="100">http://x.example/a.torrent</url>
        <url type="https" preference="90">https://fast.example/a.iso</url>
      </resources>
    </file>
  </files>
</metalink>"#;

    #[test]
    fn version_4() {
        let m = parse(V4.as_bytes()).unwrap();
        assert_eq!(m.files.len(), 2);
        let f = &m.files[0];
        assert_eq!(f.name, "example.ext");
        assert_eq!(f.size, Some(14_471_447));
        assert_eq!(f.checksum.as_ref().unwrap().algo, HashAlgo::Sha256);
        assert_eq!(f.urls, ["http://example.com/example.ext?a=1&b=2", "ftp://ftp.example.com/example.ext"]);
        assert_eq!(m.files[1].urls, ["https://b.example/second.iso"]);
        let pieces = f.pieces.as_ref().unwrap();
        assert_eq!((pieces.length, pieces.hashes.len()), (262_144, 1));
        assert_eq!(pieces.hashes[0].algo, HashAlgo::Sha1);
        assert_eq!(m.files[1].pieces, None);
    }

    #[test]
    fn strongest_complete_piece_set() {
        let xml = r#"<metalink xmlns="urn:ietf:params:xml:ns:metalink"><file name="f">
            <pieces length="4" type="sha-1"><hash>a9993e364706816aba3e25717850c26c9cd0d89d</hash></pieces>
            <pieces length="4" type="sha-256"><hash>nothex</hash></pieces>
            <pieces length="8" type="md5"><hash>900150983cd24fb0d6963f7d28e17f72</hash></pieces>
            <url>http://a.example/f</url></file></metalink>"#;
        let pieces = parse(xml.as_bytes()).unwrap().files.remove(0).pieces.unwrap();
        assert_eq!((pieces.length, pieces.hashes[0].algo), (4, HashAlgo::Sha1));
    }

    #[test]
    fn version_3() {
        let m = parse(V3.as_bytes()).unwrap();
        let f = &m.files[0];
        assert_eq!(f.checksum.as_ref().unwrap().hex, "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(f.urls, ["https://fast.example/a.iso", "http://slow.example/a.iso"]);
        assert_eq!(f.pieces.as_ref().map(|p| (p.length, p.hashes.len())), Some((50, 1)));
    }

    #[test]
    fn rejects_other_documents() {
        assert!(parse(b"<html><body>hi</body></html>").is_err());
        assert!(parse(b"not xml <<<").is_err());
    }

    #[test]
    fn detects() {
        assert!(is_metalink(Some("application/metalink4+xml; charset=utf-8"), "/x"));
        assert!(is_metalink(None, "/a/b.META4"));
        assert!(!is_metalink(Some("application/octet-stream"), "/a/b.iso"));
    }
}
