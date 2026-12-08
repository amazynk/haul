//! Messages from the extension, validated before anything reaches the app.

use haul_ipc::{AddRequest, MAX_REVIEW_LINKS, MediaSpec, ReviewLink, StreamFormat, Via};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const MAX_URL: usize = 64 << 10;
const MAX_REFERRER: usize = 8 << 10;
const MAX_COOKIES: usize = 256 << 10;
const MAX_USER_AGENT: usize = 1 << 10;
const MAX_FILENAME: usize = 255;
const SCHEMES: [&str; 4] = ["http", "https", "ftp", "magnet"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    Ping,
    Add(Box<Add>),
    Review { links: Vec<ReviewLink>, wait_for_app: bool },
}

/// A download from the browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Add {
    pub request: AddRequest,
    /// Size the browser reported, which helps match a failed task to refresh.
    pub size: Option<u64>,
    /// "Download playlist": the app lists it and lets the user pick (only where the site allows).
    pub playlist: bool,
    /// The extension already asked the Flatpak launcher to start Haul for this request.
    pub wait_for_app: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Message {
    Ping,
    Add(RawAdd),
    Review {
        links: Vec<RawAdd>,
        #[serde(default, rename = "waitForApp")]
        wait_for_app: bool,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct RawAdd {
    url: String,
    referrer: Option<String>,
    #[serde(skip_serializing)]
    cookies: Option<String>,
    user_agent: Option<String>,
    filename: Option<String>,
    size: Option<u64>,
    media: Option<RawMedia>,
    #[serde(default, skip_serializing)]
    wait_for_app: bool,
}

#[derive(Deserialize, Serialize)]
struct RawMedia {
    format: String,
    variant: Option<u64>,
}

pub fn parse(bytes: &[u8]) -> Result<Request, String> {
    let message: Message = serde_json::from_slice(bytes).map_err(|e| format!("invalid message: {e}"))?;
    match message {
        Message::Ping => Ok(Request::Ping),
        Message::Add(add) => add.validate().map(Request::Add),
        Message::Review { links, wait_for_app } => {
            if links.is_empty() || links.len() > MAX_REVIEW_LINKS {
                return Err(format!("Select between 1 and {MAX_REVIEW_LINKS} links."));
            }
            let links = links
                .into_iter()
                .map(|raw| {
                    if raw.media.is_some() {
                        return Err("Select direct links to review.".to_owned());
                    }
                    let add = raw.validate()?;
                    Ok(ReviewLink { request: add.request, size: add.size })
                })
                .collect::<Result<_, _>>()?;
            Ok(Request::Review { links, wait_for_app })
        }
    }
}

/// Only recognized browser fields go into the cold-start queue. Requests carrying cookies
/// must be delivered directly to the running app.
pub fn for_spool(bytes: &[u8]) -> Result<Option<Vec<u8>>, serde_json::Error> {
    let message: Message = serde_json::from_slice(bytes)?;
    if matches!(&message, Message::Add(add) if add.cookies.as_deref().is_none_or(str::is_empty)) {
        serde_json::to_vec(&message).map(Some)
    } else {
        Ok(None)
    }
}

impl RawAdd {
    fn validate(self) -> Result<Box<Add>, String> {
        let url = download_url(&self.url)?;
        let mut headers = Vec::new();
        if let Some(referrer) = non_empty(self.referrer) {
            check_header("referrer", &referrer, MAX_REFERRER)?;
            // Pages like about:blank or file:// have nothing worth passing on.
            if url::Url::parse(&referrer).is_ok_and(|r| matches!(r.scheme(), "http" | "https")) {
                headers.push(("Referer".to_owned(), referrer));
            }
        }
        if let Some(cookies) = non_empty(self.cookies) {
            check_header("cookies", &cookies, MAX_COOKIES)?;
            headers.push(("Cookie".to_owned(), cookies));
        }
        if let Some(agent) = non_empty(self.user_agent) {
            check_header("userAgent", &agent, MAX_USER_AGENT)?;
            headers.push(("User-Agent".to_owned(), agent));
        }
        let name = non_empty(self.filename);
        if let Some(name) = &name {
            check_filename(name)?;
        }
        let playlist = self.media.as_ref().is_some_and(|m| m.format == "playlist");
        if playlist && !url.starts_with("http") {
            return Err("playlists must be http(s)".into());
        }
        let media = match self.media.filter(|_| !playlist) {
            None => None,
            Some(m) => {
                let format = match m.format.as_str() {
                    "hls" => StreamFormat::Hls,
                    "dash" => StreamFormat::Dash,
                    "page" => StreamFormat::Page,
                    other => return Err(format!("unknown stream format: {other}")),
                };
                if !url.starts_with("http") {
                    return Err("streams must be http(s)".into());
                }
                Some(MediaSpec::new(format, m.variant))
            }
        };
        let request =
            AddRequest { url, headers, name, media, via: Some(Via::Browser), ..AddRequest::default() };
        Ok(Box::new(Add {
            request,
            size: self.size.filter(|&s| s > 0),
            playlist,
            wait_for_app: self.wait_for_app,
        }))
    }
}

fn download_url(raw: &str) -> Result<String, String> {
    if raw.len() > MAX_URL {
        return Err("url is too long".into());
    }
    let url = url::Url::parse(raw).map_err(|e| format!("invalid url: {e}"))?;
    if !SCHEMES.contains(&url.scheme()) {
        return Err(format!("unsupported url scheme: {}", url.scheme()));
    }
    if url.scheme() != "magnet" && url.host_str().is_none_or(str::is_empty) {
        return Err("url has no host".into());
    }
    Ok(url.into())
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.is_empty())
}

/// No control characters (tab aside), so nothing can smuggle in another header.
fn check_header(field: &str, value: &str, max: usize) -> Result<(), String> {
    if value.len() > max {
        return Err(format!("{field} is too long"));
    }
    if value.chars().any(|c| c != '\t' && c.is_control()) {
        return Err(format!("{field} contains invalid characters"));
    }
    Ok(())
}

fn check_filename(name: &str) -> Result<(), String> {
    let bad = name.len() > MAX_FILENAME
        || name == "."
        || name == ".."
        || name.chars().any(|c| c.is_control() || matches!(c, '/' | '\\'));
    if bad { Err("invalid filename".into()) } else { Ok(()) }
}

pub fn pong() -> Value {
    json!({ "ok": true, "version": env!("CARGO_PKG_VERSION") })
}

pub fn ok() -> Value {
    json!({ "ok": true })
}

pub fn error(message: &str) -> Value {
    json!({ "ok": false, "error": message })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add(json: &Value) -> Result<AddRequest, String> {
        match parse(json.to_string().as_bytes())? {
            Request::Add(add) => Ok(add.request),
            _ => panic!("not an add"),
        }
    }

    #[test]
    fn ping() {
        assert_eq!(parse(br#"{"type":"ping"}"#), Ok(Request::Ping));
    }

    #[test]
    fn reviews_validate_the_whole_selection_and_never_spool() {
        let review = |links: Value| json!({"type": "review", "links": links}).to_string();
        for links in [
            json!([]),
            json!([{"url":"https://example.org/one"}, {"url":"file:///bad"}]),
            json!([{"url":"https://example.org/feed", "media":{"format":"playlist"}}]),
        ] {
            assert!(parse(review(links).as_bytes()).is_err());
        }
        let valid = review(json!([{"url":"https://example.org/one"}]));
        assert!(matches!(parse(valid.as_bytes()), Ok(Request::Review { .. })));
        assert_eq!(for_spool(valid.as_bytes()).unwrap(), None);
    }

    #[test]
    fn add_passes_headers() {
        let req = add(&json!({
            "type": "add",
            "url": "https://example.com/a.iso",
            "referrer": "https://example.com/",
            "cookies": "a=b; c=d",
            "userAgent": "Mozilla/5.0",
            "filename": "a.iso",
        }))
        .unwrap();
        assert_eq!(req.url, "https://example.com/a.iso");
        assert_eq!(req.name.as_deref(), Some("a.iso"));
        let headers: Vec<_> = req.headers.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(
            headers,
            [("Referer", "https://example.com/"), ("Cookie", "a=b; c=d"), ("User-Agent", "Mozilla/5.0")]
        );
    }

    #[test]
    fn add_minimal_and_other_schemes() {
        for url in ["http://h/x", "ftp://h/x", "magnet:?xt=urn:btih:abc"] {
            let req = add(&json!({ "type": "add", "url": url, "referrer": null })).unwrap();
            assert_eq!(req.headers, []);
        }
        let req = add(&json!({ "type": "add", "url": "http://h/x", "referrer": "about:blank" })).unwrap();
        assert_eq!(req.headers, []);
    }

    #[test]
    fn rejects_bad_input() {
        let long = format!("https://h/{}", "a".repeat(MAX_URL));
        let cases = [
            json!({ "type": "add", "url": "file:///etc/passwd" }),
            json!({ "type": "add", "url": "javascript:alert(1)" }),
            json!({ "type": "add", "url": "not a url" }),
            json!({ "type": "add", "url": long }),
            json!({ "type": "add", "url": "https://h/x", "cookies": "a=b\r\nX-Evil: 1" }),
            json!({ "type": "add", "url": "https://h/x", "userAgent": "x".repeat(MAX_USER_AGENT + 1) }),
            json!({ "type": "add", "url": "https://h/x", "filename": "../x" }),
            json!({ "type": "add", "url": "https://h/x", "filename": ".." }),
            json!({ "type": "add" }),
            json!({ "type": "add", "url": "https://h/x.m3u8", "media": { "format": "rtmp" } }),
            json!({ "type": "add", "url": "ftp://h/x.m3u8", "media": { "format": "hls" } }),
        ];
        for case in cases {
            assert!(add(&case).is_err(), "{case}");
        }
        assert!(parse(br#"{"type":"nope"}"#).is_err());
        assert!(parse(b"not json").is_err());
    }

    #[test]
    fn playlists() {
        let msg =
            json!({"type": "add", "url": "https://archive.org/details/x", "media": {"format": "playlist"}});
        let Ok(Request::Add(add)) = parse(msg.to_string().as_bytes()) else { panic!() };
        assert!(add.playlist);
        assert_eq!(add.request.media, None);
        let msg = json!({"type": "add", "url": "ftp://h/x", "media": {"format": "playlist"}});
        assert!(parse(msg.to_string().as_bytes()).is_err());
    }

    #[test]
    fn media_and_size() {
        let msg = json!({
            "type": "add", "url": "https://h/master.m3u8", "size": 0,
            "media": { "format": "hls", "variant": 1_280_000 },
        });
        let Ok(Request::Add(add)) = parse(msg.to_string().as_bytes()) else { panic!() };
        assert_eq!(add.size, None);
        assert_eq!(add.request.media, Some(MediaSpec::new(StreamFormat::Hls, Some(1_280_000))));
        let msg = json!({ "type": "add", "url": "https://h/a.bin", "size": 42 });
        let Ok(Request::Add(add)) = parse(msg.to_string().as_bytes()) else { panic!() };
        assert_eq!((add.size, add.request.media), (Some(42), None));
    }
}
