use url::Url;

/// Query parameters that only track where a click came from; they never change the file.
const TRACKING: &[&str] =
    &["fbclid", "gclid", "dclid", "msclkid", "yclid", "igshid", "mc_cid", "mc_eid", "_ga", "_gl"];

/// What makes two links the same download for duplicate detection: [`haul_types::link_key`]
/// with tracking parameters (`utm_*`, `fbclid`, ...) removed.
pub fn dedupe_key(link: &str) -> String {
    let key = haul_types::link_key(link);
    let Ok(mut url) = Url::parse(&key) else { return key };
    if url.query().is_none() {
        return key;
    }
    let all = url.query_pairs().count();
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| !k.starts_with("utm_") && !TRACKING.contains(&k.as_ref()))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept.len() == all {
        return key;
    }
    if kept.is_empty() {
        url.set_query(None);
    } else {
        url.query_pairs_mut().clear().extend_pairs(kept);
    }
    url.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_tracking() {
        assert_eq!(
            dedupe_key("https://Example.com/a.iso?utm_source=x&fbclid=1#f"),
            "https://example.com/a.iso"
        );
        assert_eq!(dedupe_key("https://x.org/a?v=2&utm_medium=m"), "https://x.org/a?v=2");
        assert_eq!(dedupe_key("https://x.org/a?v=2"), dedupe_key("https://x.org/a?v=2"));
        assert_ne!(dedupe_key("https://x.org/a?v=2"), dedupe_key("https://x.org/a?v=3"));
        assert_eq!(dedupe_key("magnet:?xt=urn:btih:abc"), "magnet:?xt=urn:btih:abc");
    }
}
