use std::fmt::Write as _;

use librqbit::{Magnet, dht::Id20};

/// A magnet link, or an http(s) URL of a `.torrent` file.
pub fn is_torrent_link(link: &str) -> bool {
    let link = link.trim();
    if is_magnet(link) {
        return true;
    }
    let lower = link.to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("http://").or_else(|| lower.strip_prefix("https://")) else {
        return false;
    };
    let path = rest.split(['?', '#']).next().unwrap_or(rest);
    path.contains('/') && path.ends_with(".torrent")
}

fn is_magnet(link: &str) -> bool {
    link.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("magnet:"))
}

/// The `BitTorrent` v1 info hash of a magnet link, as lowercase hex.
pub fn magnet_info_hash(link: &str) -> Option<String> {
    magnet_id(link).map(|id| id.as_string())
}

/// A magnet link's display name (`dn`).
pub fn magnet_name(link: &str) -> Option<String> {
    let link = link.trim();
    if !is_magnet(link) {
        return None;
    }
    Magnet::parse(link).ok()?.name
}

pub(crate) fn magnet_id(link: &str) -> Option<Id20> {
    let link = link.trim();
    if !is_magnet(link) {
        return None;
    }
    Magnet::parse(link).ok()?.as_id20()
}

/// A magnet link naming `hash`, with `name` as its display name.
pub(crate) fn magnet(hash: Id20, name: Option<&str>) -> String {
    let mut link = format!("magnet:?xt=urn:btih:{}", hash.as_string());
    if let Some(name) = name.filter(|n| !n.is_empty()) {
        link.push_str("&dn=");
        for byte in name.bytes() {
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                link.push(char::from(byte));
            } else {
                let _ = write!(link, "%{byte:02X}");
            }
        }
    }
    link
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "a621779b5e3d486e127c3efbca9b6f8d135f52e5";

    #[test]
    fn recognises_links() {
        assert!(is_torrent_link(&format!("magnet:?xt=urn:btih:{HASH}")));
        assert!(is_torrent_link(" MAGNET:?xt=urn:btih:x"));
        assert!(is_torrent_link("https://example.com/a/ubuntu.iso.torrent?x=1"));
        assert!(!is_torrent_link("https://example.com/ubuntu.iso"));
        assert!(!is_torrent_link("https://example.torrent"));
        assert!(!is_torrent_link("ftp://example.com/a.torrent"));
    }

    #[test]
    fn magnet_round_trip() {
        let id = magnet_id(&format!("magnet:?xt=urn:btih:{HASH}&dn=x")).unwrap();
        assert_eq!(id.as_string(), HASH);
        let link = magnet(id, Some("Big Buck Bunny/1080p.mkv"));
        assert_eq!(link, format!("magnet:?xt=urn:btih:{HASH}&dn=Big%20Buck%20Bunny%2F1080p.mkv"));
        let parsed = Magnet::parse(&link).unwrap();
        assert_eq!(parsed.name.as_deref(), Some("Big Buck Bunny/1080p.mkv"));
        assert_eq!(magnet_info_hash(&link).as_deref(), Some(HASH));
        assert_eq!(magnet_name(&link).as_deref(), Some("Big Buck Bunny/1080p.mkv"));
        assert_eq!(magnet_info_hash("https://x/a.torrent"), None);
    }
}
