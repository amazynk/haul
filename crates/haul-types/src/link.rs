use url::Url;

/// Whether a browser's request headers belong to both HTTP URLs, including scheme and port.
pub fn same_http_origin(a: &str, b: &str) -> bool {
    let (Ok(a), Ok(b)) = (Url::parse(a), Url::parse(b)) else { return false };
    matches!(a.scheme(), "http" | "https") && a.origin() == b.origin()
}

/// Identity of a download link: equal keys mean the same download. Normalises what URL
/// parsing normalises (scheme and host case, default port, dot segments) and drops the
/// fragment, which never reaches the server.
pub fn link_key(link: &str) -> String {
    let link = link.trim();
    match Url::parse(link) {
        Ok(mut url) => {
            url.set_fragment(None);
            url.into()
        }
        Err(_) => link.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_link_same_key() {
        let a = link_key("https://Example.com:443/a/./b.iso#top");
        assert_eq!(a, link_key(" https://example.com/a/b.iso\n"));
        assert_ne!(a, link_key("https://example.com/a/b.iso?v=2"));
        assert_eq!(link_key("not a url"), "not a url");
    }
}
