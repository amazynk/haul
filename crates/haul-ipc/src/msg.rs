//! Translatable host messages: an id and named arguments, never a finished English sentence.
//!
//! The host says what happened with a [`Msg`]; clients look `(id, English)` up in their
//! catalogs (`msgctxt` is the id, `msgid` the English template, `{name}` placeholders) and fill
//! in the arguments, so download failures and baler's, yt-dlp's and the playlist checks'
//! problems read in the user's language. [`Msg::render_en`] gives the English; `Display` adds
//! an error's own words when the message keeps them aside ([`Msg::words`]), for logs and the
//! command line.
//! The table [`EN`] is what `tools/extract.py` reads into the catalogs.

use std::{borrow::Cow, fmt};

use serde::{Deserialize, Deserializer, Serialize};

/// A message id with its named arguments (values are text already: paths, names, numbers).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Msg {
    pub id: String,
    pub args: Vec<(String, String)>,
}

/// Text that comes from elsewhere and isn't Haul's to translate, e.g. a program's own words.
pub const TEXT: &str = "text";

impl Msg {
    pub fn new(id: &str) -> Self {
        Self { id: id.to_owned(), args: Vec::new() }
    }

    /// Adds (or replaces) the argument `name`.
    #[must_use]
    pub fn with(mut self, name: &str, value: impl fmt::Display) -> Self {
        let value = value.to_string();
        match self.args.iter_mut().find(|(n, _)| n == name) {
            Some(arg) => arg.1 = value,
            None => self.args.push((name.to_owned(), value)),
        }
        self
    }

    /// Words shown as they are.
    pub fn text(text: impl Into<String>) -> Self {
        Self::new(TEXT).with("text", text.into())
    }

    pub fn arg(&self, name: &str) -> Option<&str> {
        self.args.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }

    /// The English template: the table's, or for an id it doesn't know (a newer host), the id.
    pub fn template(&self) -> Cow<'static, str> {
        english(&self.id).map_or_else(|| Cow::Owned(self.id.clone()), Cow::Borrowed)
    }

    /// The English text with the arguments filled in.
    pub fn render_en(&self) -> String {
        fill(&self.template(), |name| self.arg(name).map(str::to_owned))
    }

    /// The error's own words kept with the message but not shown in it (a download failure's,
    /// say): for logs and details, never translated.
    pub fn words(&self) -> Option<&str> {
        self.arg("error").filter(|_| !placeholders(&self.template()).contains(&"error"))
    }

    /// yt-dlp's error (its last line, or Haul's words about it), in a few common kinds; the
    /// rest keep yt-dlp's own words.
    pub fn from_ytdlp(error: &str) -> Self {
        let raw = error.strip_prefix("yt-dlp: ").unwrap_or(error).trim();
        let lower = raw.to_ascii_lowercase();
        let has = |needles: &[&str]| needles.iter().any(|n| lower.contains(n));
        let id = if raw == crate::NO_YTDLP {
            "ytdlp-missing"
        } else if has(&["unsupported url"]) {
            "ytdlp-unsupported-url"
        } else if has(&["drm"]) {
            "ytdlp-drm"
        } else if has(&["private video", "this video is private"]) {
            "ytdlp-private"
        } else if has(&["sign in", "login required", "log in", "--cookies", "authentication"]) {
            "ytdlp-sign-in"
        } else if has(&["your country", "geo restrict", "geo-restrict", "not available in your"]) {
            "ytdlp-geo"
        } else if has(&["http error 429", "too many requests", "rate-limit", "rate limit"]) {
            "ytdlp-rate-limited"
        } else if has(&["http error 404", "not found"]) {
            "ytdlp-not-found"
        } else if has(&["requested format is not available"]) {
            "ytdlp-format"
        } else if has(&["video unavailable", "is not available", "has been removed", "no longer available"]) {
            "ytdlp-unavailable"
        } else if raw == "not a playlist" {
            "ytdlp-not-playlist"
        } else if has(&["no standalone build"]) {
            "ytdlp-no-build"
        } else if has(&["doesn't match the release"]) {
            "ytdlp-checksum"
        } else if has(&["doesn't run on this computer"]) {
            "ytdlp-wont-run"
        } else {
            return Self::new("ytdlp-failed").with("error", raw);
        };
        Self::new(id)
    }
}

impl fmt::Display for Msg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.render_en())?;
        match self.words() {
            Some(words) => write!(f, " ({words})"),
            None => Ok(()),
        }
    }
}

/// Messages saved by older versions as plain text (in the JSON store) read as [`Msg::text`];
/// on the binary wire it's always the full form.
impl<'de> Deserialize<'de> for Msg {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Full {
            id: String,
            #[serde(default)]
            args: Vec<(String, String)>,
        }
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Saved {
            Text(String),
            Full(Full),
        }
        if d.is_human_readable() {
            Ok(match Saved::deserialize(d)? {
                Saved::Text(text) => Self::text(text),
                Saved::Full(Full { id, args }) => Self { id, args },
            })
        } else {
            let Full { id, args } = Full::deserialize(d)?;
            Ok(Self { id, args })
        }
    }
}

/// Fills `{name}` placeholders from `value`; unknown names stay as they are.
pub fn fill(template: &str, value: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(template.len() + 16);
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            out.push_str(&rest[open..]);
            return out;
        };
        let name = &after[..close];
        if let Some(v) = value(name) {
            out.push_str(&v);
        } else {
            out.push('{');
            out.push_str(name);
            out.push('}');
        }
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    out
}

/// The English template for `id`.
pub fn english(id: &str) -> Option<&'static str> {
    EN.iter().find(|(k, _)| *k == id).map(|(_, v)| *v)
}

/// Placeholder names in a template.
pub fn placeholders(template: &str) -> Vec<&str> {
    let mut names = Vec::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else { break };
        names.push(&after[..close]);
        rest = &after[close + 1..];
    }
    names
}

/// Every message id with its English template. Ids: lowercase ASCII, digits and hyphens.
pub const EN: &[(&str, &str)] = &[
    ("text", "{text}"),
    // ── Why a download failed (crate::failure) ──
    ("download-duplicate", "Already downloaded"),
    ("download-infected", "Flagged by the virus scanner"),
    ("download-login-needed", "Login needed"),
    ("download-login-refused", "Login refused"),
    ("download-passphrase-needed", "Key passphrase needed"),
    ("download-checksum", "Checksum mismatch"),
    ("download-dns", "Couldn't find the server"),
    ("download-refused", "The server refused the connection"),
    ("download-unreachable", "The network can't reach the server"),
    ("download-timeout", "The server took too long to answer"),
    ("download-tls", "Couldn't make a secure connection"),
    ("download-connection-lost", "The connection was lost"),
    ("download-not-found", "Not found on the server (404)"),
    ("download-forbidden", "The server refused access (403)"),
    ("download-gone", "Removed from the server (410)"),
    ("download-server-error", "Server error (HTTP {code})"),
    ("download-http-status", "The server answered HTTP {code}"),
    ("download-throttled", "The server is limiting downloads (HTTP {code})"),
    ("download-disk-full", "The disk is full"),
    ("download-no-permission", "No permission to write there"),
    ("download-changed", "The file changed on the server"),
    ("download-redirects", "Too many redirects"),
    ("download-host-key", "The server's SSH key isn't trusted"),
    ("download-no-torrents", "BitTorrent isn't available"),
    ("download-torrent-failed", "The torrent couldn't be downloaded: {error}"),
    ("seed-failed", "Seeding couldn't start: {error}"),
    ("download-needs-ffmpeg", "{what} needs ffmpeg, which isn't installed"),
    ("download-ffmpeg-failed", "ffmpeg failed: {error}"),
    // ── The command line ──
    (
        "get-already-listed",
        "This link is already in Haul's list, saving to {path}; remove it there to download it somewhere else.",
    ),
    // ── Unpacking with baler ──
    ("unpack-no-baler", "Baler isn't installed."),
    ("unpack-gui-only", "This Baler can only open archives in its window."),
    (
        "unpack-flatpak-password",
        "The Baler Flatpak can't be given a password safely; open the archive in Baler instead.",
    ),
    (
        "unpack-host-password",
        "Baler outside Haul's Flatpak can't be given a password safely; open the archive in Baler instead.",
    ),
    ("unpack-start-failed", "Baler couldn't be started: {error}"),
    ("unpack-disk-full", "The disk is full."),
    ("unpack-not-archive", "Baler doesn't recognise this file as an archive."),
    ("unpack-damaged", "The archive is damaged."),
    ("unpack-too-big", "It would unpack to more than the size limit allows."),
    ("unpack-unsupported", "Baler can't unpack this kind of archive yet."),
    ("unpack-part-missing", "A part of the split archive is missing."),
    ("unpack-no-permission", "Haul isn't allowed to write next to the archive."),
    ("unpack-no-reason", "Baler stopped without saying why."),
    ("unpack-failed", "Baler couldn't unpack it: {error}"),
    ("baler-no-window", "Baler's window isn't installed."),
    ("baler-open-failed", "Baler couldn't be opened: {error}"),
    ("baler-no-suite", "Haul couldn't find an installer for Baler."),
    ("baler-install-failed", "Installing Baler didn't work: {error}"),
    // ── Playlists ──
    ("playlist-not-allowed", "{site} no longer allows downloading whole playlists."),
    (
        "policy-unknown",
        "Haul doesn't know whether this site's terms allow downloading whole playlists, so it downloads one video at a time.",
    ),
    // ── yt-dlp ──
    ("ytdlp-missing", "This page needs yt-dlp, which isn't installed."),
    ("ytdlp-unsupported-url", "yt-dlp doesn't know this site."),
    ("ytdlp-drm", "The video is copy-protected (DRM); Haul doesn't download protected videos."),
    ("ytdlp-private", "The video is private."),
    ("ytdlp-sign-in", "The site wants you to sign in first."),
    ("ytdlp-geo", "The video isn't available in your country."),
    ("ytdlp-rate-limited", "The site is limiting requests; try again later."),
    ("ytdlp-not-found", "The page wasn't found."),
    ("ytdlp-format", "The chosen quality isn't available for this video."),
    ("ytdlp-unavailable", "The video isn't available."),
    ("ytdlp-not-playlist", "yt-dlp found no playlist there."),
    ("ytdlp-failed", "yt-dlp couldn't read the page: {error}"),
    ("ytdlp-no-tools-dir", "Haul can't keep its own copy of yt-dlp here."),
    ("ytdlp-no-build", "yt-dlp publishes no ready-made copy for this computer."),
    ("ytdlp-checksum", "The downloaded yt-dlp didn't match the release's checksums; nothing was installed."),
    ("ytdlp-wont-run", "The downloaded yt-dlp doesn't run on this computer."),
    ("ytdlp-delete-failed", "Couldn't delete yt-dlp: {error}"),
    ("ytdlp-install-failed", "Getting yt-dlp didn't work: {error}"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_in_english() {
        let m = Msg::new("unpack-failed").with("error", "bad");
        assert_eq!(m.render_en(), "Baler couldn't unpack it: bad");
        assert_eq!(Msg::text("as is {x}").to_string(), "as is {x}");
        assert_eq!(Msg::new("from-a-newer-host").to_string(), "from-a-newer-host");
        assert_eq!(Msg::new("unpack-failed").to_string(), "Baler couldn't unpack it: {error}");
        let dns = Msg::new("download-dns").with("error", "dns error: no such host");
        assert_eq!(dns.render_en(), "Couldn't find the server");
        assert_eq!(dns.words(), Some("dns error: no such host"));
        assert_eq!(dns.to_string(), "Couldn't find the server (dns error: no such host)");
        assert_eq!(m.words(), None, "shown in the message already");
    }

    #[test]
    fn the_table_is_well_formed() {
        let mut ids: Vec<&str> = EN.iter().map(|(id, _)| *id).collect();
        assert!(
            ids.iter()
                .all(|id| id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'))
        );
        ids.sort_unstable();
        let n = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), n, "an id is listed twice");
    }

    #[test]
    fn yt_dlp_errors() {
        let id = |e: &str| Msg::from_ytdlp(e).id;
        assert_eq!(id(crate::NO_YTDLP), "ytdlp-missing");
        assert_eq!(id("yt-dlp: [generic] Unsupported URL: https://x"), "ytdlp-unsupported-url");
        assert_eq!(id("[youtube] x: Private video. Sign in if you've been granted access"), "ytdlp-private");
        assert_eq!(id("[youtube] x: Sign in to confirm you're not a bot"), "ytdlp-sign-in");
        assert_eq!(id("The uploader has not made this video available in your country"), "ytdlp-geo");
        assert_eq!(id("unable to download webpage: HTTP Error 404: Not Found"), "ytdlp-not-found");
        assert_eq!(id("HTTP Error 429: Too Many Requests"), "ytdlp-rate-limited");
        assert_eq!(id("[vimeo] 1: Video unavailable"), "ytdlp-unavailable");
        let other = Msg::from_ytdlp("yt-dlp: something odd");
        assert_eq!((other.id.as_str(), other.arg("error")), ("ytdlp-failed", Some("something odd")));
    }

    #[test]
    fn old_plain_text_still_reads() {
        let m: Msg = serde_json::from_str(r#""the disk is full""#).unwrap();
        assert_eq!(m, Msg::text("the disk is full"));
        let m = Msg::new("unpack-failed").with("error", "x");
        let json = serde_json::to_string(&m).unwrap();
        assert_eq!(serde_json::from_str::<Msg>(&json).unwrap(), m);
        let wire = postcard::to_allocvec(&m).unwrap();
        assert_eq!(postcard::from_bytes::<Msg>(&wire).unwrap(), m);
    }
}
