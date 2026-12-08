use haul_ipc::{AddRequest, Checksum, HashAlgo};

use crate::{Collector, is_supported, non_empty};

/// URI lines (tab-separated mirrors), each followed by indented `option=value` lines.
pub(super) fn parse(text: &str, out: &mut Collector) {
    let mut current: Option<Entry> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = option(line) {
            if let Some(entry) = current.as_mut() {
                entry.apply(key, value);
            }
            continue;
        }
        if line.starts_with(char::is_whitespace) {
            continue;
        }
        if let Some(entry) = current.replace(Entry::new(trimmed)) {
            entry.add(out);
        }
    }
    if let Some(entry) = current {
        entry.add(out);
    }
}

/// An indented `key=value` line.
pub(super) fn option(line: &str) -> Option<(&str, &str)> {
    if !line.starts_with(char::is_whitespace) {
        return None;
    }
    let (key, value) = line.trim().split_once('=')?;
    let valid = !key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    valid.then_some((key, value.trim()))
}

#[derive(Debug)]
struct Entry<'a> {
    uris: &'a str,
    dir: Option<&'a str>,
    name: Option<&'a str>,
    headers: Vec<(String, String)>,
    checksum: Option<Checksum>,
}

impl<'a> Entry<'a> {
    fn new(uris: &'a str) -> Self {
        Self { uris, dir: None, name: None, headers: Vec::new(), checksum: None }
    }

    fn apply(&mut self, key: &str, value: &'a str) {
        match key {
            "dir" => self.dir = Some(value),
            "out" => self.name = Some(value),
            "header" => {
                if let Some((name, value)) = value.split_once(':') {
                    self.headers.push((name.trim().to_owned(), value.trim().to_owned()));
                }
            }
            // `*` makes aria2 use the URI itself, which the engine does anyway.
            "referer" if value != "*" => self.headers.push(("Referer".to_owned(), value.to_owned())),
            "user-agent" => self.headers.push(("User-Agent".to_owned(), value.to_owned())),
            // `checksum=sha-256=<hex>`
            "checksum" => {
                self.checksum = value
                    .split_once('=')
                    .and_then(|(algo, hex)| Checksum::new(HashAlgo::from_name(algo)?, hex).ok());
            }
            _ => {}
        }
    }

    /// The first usable URI is the download; the other URIs on the line are its mirrors.
    fn add(self, out: &mut Collector) {
        let uris: Vec<&str> = self.uris.split('\t').map(str::trim).filter(|u| !u.is_empty()).collect();
        let url = uris.iter().position(|u| is_supported(u)).unwrap_or(0);
        let mirrors = uris.iter().enumerate().filter(|&(i, _)| i != url).map(|(_, u)| (*u).to_owned());
        out.push(AddRequest {
            url: uris.get(url).copied().unwrap_or_default().to_owned(),
            dir: non_empty(self.dir).map(Into::into),
            headers: self.headers,
            name: non_empty(self.name).map(str::to_owned),
            mirrors: mirrors.collect(),
            checksum: self.checksum,
            ..AddRequest::default()
        });
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::{Format, parse};

    const CHECKSUM: &str = "sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
    const SESSION: &str = "\
https://mirror1.example.org/debian.iso\thttps://mirror2.example.org/debian.iso\tmagnet:?xt=urn:btih:00\thttps://mirror1.example.org/debian.iso
 gid=2089b05ecca3d829
 checksum=sha-256=9F86D081884C7D659A2FEAA0C55AD015A3BF4F1B2B0B822CD15D6C15B0F00A08
 dir=/home/me/Downloads
 out=debian.iso
 header=Cookie: a=b
 header=Accept-Language: en
 referer=https://example.org/
 user-agent=aria2/1.37.0
 pause=true
# a comment
magnet:?xt=urn:btih:248d0a1cd08284299de78d5c1ed359bb46717d8c
\tdir=/srv/torrents
\tselect-file=1
http://example.org/a.zip
 referer=*
gopher://old.example.org/x
";

    #[test]
    fn aria2_session_options() {
        let import = parse(SESSION, Some("aria2.session")).unwrap();
        assert_eq!(import.format, Format::Aria2);
        assert_eq!(import.requests.len(), 3);
        assert_eq!(import.skipped, 1);
        let iso = &import.requests[0];
        assert_eq!(iso.url, "https://mirror1.example.org/debian.iso");
        assert_eq!(iso.dir.as_deref(), Some(Path::new("/home/me/Downloads")));
        let headers: Vec<_> = iso.headers.iter().map(|(n, v)| format!("{n}: {v}")).collect();
        assert_eq!(
            headers,
            [
                "Cookie: a=b",
                "Accept-Language: en",
                "Referer: https://example.org/",
                "User-Agent: aria2/1.37.0"
            ]
        );
        assert_eq!(iso.name.as_deref(), Some("debian.iso"));
        assert_eq!(iso.mirrors, ["https://mirror2.example.org/debian.iso"]);
        assert_eq!(iso.checksum.as_ref().map(ToString::to_string).as_deref(), Some(CHECKSUM));
        assert!(iso.paused);
        assert_eq!(import.requests[1].mirrors, Vec::<String>::new());
    }

    #[test]
    fn aria2_input_file_magnet_with_tab_options() {
        let import = parse(SESSION, Some("input.txt")).unwrap();
        assert_eq!(import.format, Format::Aria2);
        let magnet = &import.requests[1];
        assert!(magnet.url.starts_with("magnet:?xt=urn:btih:"));
        assert_eq!(magnet.dir.as_deref(), Some(Path::new("/srv/torrents")));
        assert_eq!(import.requests[2].headers, Vec::new());
    }

    #[test]
    fn aria2_mirrors_prefer_first_supported() {
        let import =
            parse("sftp://a.example/x\thttps://b.example/x\tftp://c.example/x\n dir=/tmp\n", None).unwrap();
        assert_eq!(import.requests[0].url, "https://b.example/x");
        assert_eq!(import.requests[0].mirrors, ["ftp://c.example/x"]);
    }

    #[test]
    fn aria2_bad_checksum_is_ignored() {
        let import = parse("https://a.example/x\n checksum=sha-256=nothex\n", Some("a.session")).unwrap();
        assert_eq!(import.requests[0].checksum, None);
    }
}
