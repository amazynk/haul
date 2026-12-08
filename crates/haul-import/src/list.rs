use crate::Collector;

pub(super) fn parse(text: &str, out: &mut Collector) {
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        out.add_text(line, None, None, &[]);
    }
}

#[cfg(test)]
mod tests {
    use crate::{Format, parse};

    #[test]
    fn url_list_skips_comments_and_blanks() {
        let text = "# exported\r\nhttps://a.example/1.iso\r\n\r\n  ftp://b.example/2.tar  \r\nmagnet:?xt=urn:btih:abc\r\nnot a url\r\n";
        let import = parse(text, Some("urls.txt")).unwrap();
        assert_eq!(import.format, Format::UrlList);
        let urls: Vec<_> = import.requests.iter().map(|r| r.url.as_str()).collect();
        assert_eq!(urls, ["https://a.example/1.iso", "ftp://b.example/2.tar", "magnet:?xt=urn:btih:abc"]);
        assert_eq!(import.skipped, 1);
        assert!(import.requests.iter().all(|r| r.paused && r.dir.is_none() && r.headers.is_empty()));
    }
}
