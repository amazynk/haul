//! Which sites Haul offers whole playlists and channels for, from `data/bulk-policy.toml`, keyed
//! by yt-dlp extractor. Unknown extractors are single-only: one video at a time.

use std::sync::LazyLock;

use serde::Deserialize;

const DATA: &str = include_str!("../data/bulk-policy.toml");

/// Haul's name for yt-dlp's Generic extractor on a link that looks like a podcast feed.
pub const GENERIC_FEED: &str = "GenericFeed";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum State {
    Allowed,
    SingleOnly,
}

/// One site's entry.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Site {
    pub name: String,
    pub extractors: Vec<String>,
    pub state: State,
    pub reason: String,
    pub source: String,
    #[serde(default)]
    pub hosts: Vec<String>,
    pub checked: String,
}

#[derive(Debug, Deserialize)]
struct File {
    site: Vec<Site>,
}

/// Every site in the policy file; empty if it doesn't parse (a test makes sure it does).
pub fn sites() -> &'static [Site] {
    static SITES: LazyLock<Vec<Site>> = LazyLock::new(|| {
        toml::from_str::<File>(DATA).map_or_else(
            |e| {
                tracing::error!(error = %e, "the playlist site policy doesn't parse; every site is single-only");
                Vec::new()
            },
            |f| f.site,
        )
    });
    &SITES
}

/// Why an unknown site is single-only.
pub const UNKNOWN: &str = "Haul doesn't know whether this site's terms allow downloading whole playlists, so it downloads one video at a time.";

/// What the policy says about a playlist from `extractor`, found at `url`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    /// The site's name, or the extractor's for an unknown one.
    pub site: String,
    pub state: State,
    pub reason: String,
    /// The reason's message id for translations: `policy-<site>`, `policy-unknown`.
    pub reason_id: String,
    pub source: Option<String>,
}

/// The message id of a site's reason: `policy-` and its name in lower case, words joined by `-`.
pub fn reason_id(site: &str) -> String {
    let mut id = String::from("policy");
    for word in site.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()) {
        id.push('-');
        id.push_str(&word.to_ascii_lowercase());
    }
    id
}

/// The policy for a playlist yt-dlp's `extractor` found at `url`.
pub fn verdict(extractor: &str, url: &str) -> Verdict {
    let key = if extractor.eq_ignore_ascii_case("Generic") && looks_like_feed(url) {
        GENERIC_FEED
    } else {
        extractor
    };
    match sites().iter().find(|s| s.extractors.iter().any(|e| e.eq_ignore_ascii_case(key))) {
        Some(site) => Verdict {
            site: site.name.clone(),
            state: site.state,
            reason: site.reason.clone(),
            reason_id: reason_id(&site.name),
            source: Some(site.source.clone()),
        },
        None => Verdict {
            site: extractor.to_owned(),
            state: State::SingleOnly,
            reason: UNKNOWN.to_owned(),
            reason_id: "policy-unknown".to_owned(),
            source: None,
        },
    }
}

/// `…/feed`, `….rss`, `…/podcast.xml` and the like.
fn looks_like_feed(url: &str) -> bool {
    let Ok(url) = url::Url::parse(url) else { return false };
    let path = url.path().to_ascii_lowercase();
    let last = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    [".rss", ".xml", ".atom"].iter().any(|e| last.ends_with(e))
        || ["feed", "rss", "atom", "podcast.xml"].contains(&last)
        || url.query_pairs().any(|(k, v)| k == "format" && (v == "rss" || v == "atom"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_policy_file_is_complete() {
        let sites = sites();
        assert!(sites.len() >= 25, "every researched site is listed");
        for s in sites {
            assert!(!s.reason.is_empty() && s.source.starts_with("https://"), "{}", s.name);
            assert!(
                s.hosts.is_empty() || s.state == State::Allowed,
                "{}: hosts only for allowed sites",
                s.name
            );
            assert_eq!(s.checked.len(), 10, "{}", s.name);
        }
        let mut ids: Vec<String> = sites.iter().map(|s| reason_id(&s.name)).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), sites.len(), "two sites' reasons share a message id");
        assert_eq!(reason_id("BBC iPlayer"), "policy-bbc-iplayer");
        let mut keys: Vec<String> =
            sites.iter().flat_map(|s| &s.extractors).map(|e| e.to_ascii_lowercase()).collect();
        let n = keys.len();
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), n, "an extractor is listed twice");
    }

    #[test]
    fn the_browser_extension_offers_playlists_on_the_same_sites() {
        let ts =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../extension/src/playlists.ts"))
                .unwrap();
        let line = ts.lines().find(|l| l.contains("PLAYLIST_HOSTS:")).unwrap();
        let mut theirs: Vec<&str> = line.split('"').skip(1).step_by(2).collect();
        let mut ours: Vec<&str> = sites()
            .iter()
            .filter(|s| s.state == State::Allowed)
            .flat_map(|s| &s.hosts)
            .map(String::as_str)
            .collect();
        theirs.sort_unstable();
        ours.sort_unstable();
        assert_eq!(theirs, ours);
    }

    #[test]
    fn verdicts() {
        assert_eq!(verdict("YoutubeTab", "https://www.youtube.com/@x").state, State::SingleOnly);
        assert_eq!(verdict("archiveorg", "https://archive.org/details/x").state, State::Allowed);
        let unknown = verdict("SomethingNew", "https://new.example/list");
        assert_eq!((unknown.state, unknown.source), (State::SingleOnly, None));
        assert_eq!(verdict("Generic", "https://pod.example/feed/").state, State::Allowed);
        assert_eq!(verdict("Generic", "https://pod.example/show.rss").state, State::Allowed);
        assert_eq!(verdict("Generic", "https://blog.example/post-with-videos").state, State::SingleOnly);
    }
}
