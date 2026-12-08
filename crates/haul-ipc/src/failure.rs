//! Why a download failed, as a [`Msg`] clients put in their own words.
//!
//! The host turns the error that ended a download into a [`Msg`] ([`Msg::failure`]): the usual
//! reasons get their own id (`download-dns`, `download-not-found`…) with the error's own words
//! kept in the `error` argument for logs; anything else is the error's words as they are.
//! [`Failure`] is how the host recognises them: from the kind of an I/O error among the causes,
//! else from the error's text. Reasons older versions saved as text are read the same way
//! ([`Msg::failure_text`]), so they show in the user's language too.

use std::{error::Error, io};

use crate::{CHECKSUM_MISMATCH, DUPLICATE, INFECTED, KEY_PASSPHRASE_NEEDED, LOGIN_FAILED, LOGIN_NEEDED, Msg};

/// `State::Failed` id when a torrent is added but there is no torrent session.
pub const NO_TORRENTS: &str = "download-no-torrents";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    LoginNeeded,
    LoginFailed,
    Checksum,
    /// The server's name didn't resolve.
    Dns,
    Refused,
    Unreachable,
    Timeout,
    Tls,
    /// The connection dropped mid-transfer.
    ConnectionLost,
    NotFound,
    Forbidden,
    Gone,
    /// HTTP 5xx.
    Server(u16),
    /// Any other HTTP status.
    Status(u16),
    Throttled(u16),
    DiskFull,
    PermissionDenied,
    /// The remote file changed while resuming.
    Changed,
    Redirects,
    /// SFTP: the server's key isn't in `known_hosts` or doesn't match it.
    HostKey,
}

impl Failure {
    /// What an HTTP status means for a download.
    pub fn of_status(code: u16) -> Self {
        match code {
            401 => Self::LoginNeeded,
            403 => Self::Forbidden,
            404 => Self::NotFound,
            410 => Self::Gone,
            500..=599 => Self::Server(code),
            _ => Self::Status(code),
        }
    }

    /// The failure an I/O error's kind names, if it's a common one.
    pub fn of_io(kind: io::ErrorKind) -> Option<Self> {
        use io::ErrorKind as K;
        Some(match kind {
            K::StorageFull | K::QuotaExceeded => Self::DiskFull,
            K::PermissionDenied | K::ReadOnlyFilesystem => Self::PermissionDenied,
            K::ConnectionRefused => Self::Refused,
            K::NetworkUnreachable | K::HostUnreachable => Self::Unreachable,
            K::TimedOut => Self::Timeout,
            K::ConnectionReset | K::ConnectionAborted | K::BrokenPipe => Self::ConnectionLost,
            _ => return None,
        })
    }

    /// The failure an error names: from the kind of an I/O error among its causes, else from
    /// its text ([`describe`]).
    pub fn of_error(error: &(dyn Error + 'static)) -> Option<Self> {
        let mut cause = Some(error);
        while let Some(e) = cause {
            if let Some(found) = e.downcast_ref::<io::Error>().and_then(|io| Self::of_io(io.kind())) {
                return Some(found);
            }
            cause = e.source();
        }
        Self::of(&describe(error))
    }

    /// The failure a reason's text names, if it's a common one.
    pub fn of(reason: &str) -> Option<Self> {
        let text = reason.to_ascii_lowercase();
        let has = |needles: &[&str]| needles.iter().any(|n| text.contains(n));
        if let Some(code) = status(&text, "rate limiting (http ") {
            return Some(Self::Throttled(code));
        }
        if let Some(code) = status(&text, "server returned http ") {
            return Some(Self::of_status(code));
        }
        let found =
            if has(&["no space left", "(os error 28)", "not enough space on the disk", "(os error 112)"]) {
                Self::DiskFull
            } else if has(&["permission denied", "(os error 13)", "access is denied", "(os error 5)"]) {
                Self::PermissionDenied
            } else if has(&[
                "dns error",
                "failed to lookup address",
                "name or service not known",
                "no such host is known",
                "nodename nor servname",
                "temporary failure in name resolution",
                "has no address",
            ]) {
                Self::Dns
            } else if has(&[
                "connection refused",
                "actively refused",
                "(os error 111)",
                "(os error 61)",
                "(os error 10061)",
            ]) {
                Self::Refused
            } else if has(&["network is unreachable", "no route to host", "(os error 101)", "(os error 113)"])
            {
                Self::Unreachable
            } else if has(&["timed out", "no data received for too long"]) {
                Self::Timeout
            } else if has(&["certificate", "tls", "ftps:", "handshake"]) {
                Self::Tls
            } else if has(&["host key", "not a known host"]) {
                Self::HostKey
            } else if has(&["connection reset", "connection closed", "response ended early", "broken pipe"]) {
                Self::ConnectionLost
            } else if has(&["remote file changed"]) {
                Self::Changed
            } else if has(&["too many redirects"]) {
                Self::Redirects
            } else {
                return None;
            };
        Some(found)
    }

    /// Its message id.
    pub fn id(self) -> &'static str {
        match self {
            Self::LoginNeeded => LOGIN_NEEDED,
            Self::LoginFailed => LOGIN_FAILED,
            Self::Checksum => CHECKSUM_MISMATCH,
            Self::Dns => "download-dns",
            Self::Refused => "download-refused",
            Self::Unreachable => "download-unreachable",
            Self::Timeout => "download-timeout",
            Self::Tls => "download-tls",
            Self::ConnectionLost => "download-connection-lost",
            Self::NotFound => "download-not-found",
            Self::Forbidden => "download-forbidden",
            Self::Gone => "download-gone",
            Self::Server(_) => "download-server-error",
            Self::Status(_) => "download-http-status",
            Self::Throttled(_) => "download-throttled",
            Self::DiskFull => "download-disk-full",
            Self::PermissionDenied => "download-no-permission",
            Self::Changed => "download-changed",
            Self::Redirects => "download-redirects",
            Self::HostKey => "download-host-key",
        }
    }

    /// The message, with the HTTP status as `code` where there is one.
    pub fn msg(self) -> Msg {
        let msg = Msg::new(self.id());
        match self {
            Self::Server(code) | Self::Status(code) | Self::Throttled(code) => msg.with("code", code),
            _ => msg,
        }
    }

    /// The failure a message names (one [`Failure::msg`] made).
    pub fn of_msg(msg: &Msg) -> Option<Self> {
        let code = || msg.arg("code").and_then(|c| c.parse().ok());
        Some(match msg.id.as_str() {
            "download-server-error" => Self::Server(code()?),
            "download-http-status" => Self::Status(code()?),
            "download-throttled" => Self::Throttled(code()?),
            id => ALL.iter().copied().find(|f| f.id() == id)?,
        })
    }

    /// A short name that stays the same across versions, for logs and scripts.
    pub fn code(self) -> &'static str {
        match self {
            Self::LoginNeeded => "login-needed",
            Self::LoginFailed => "login-failed",
            Self::Checksum => "checksum",
            Self::Dns => "dns",
            Self::Refused => "refused",
            Self::Unreachable => "unreachable",
            Self::Timeout => "timeout",
            Self::Tls => "tls",
            Self::ConnectionLost => "connection-lost",
            Self::NotFound => "not-found",
            Self::Forbidden => "forbidden",
            Self::Gone => "gone",
            Self::Server(_) => "server-error",
            Self::Status(_) => "http-status",
            Self::Throttled(_) => "throttled",
            Self::DiskFull => "disk-full",
            Self::PermissionDenied => "permission-denied",
            Self::Changed => "changed",
            Self::Redirects => "redirects",
            Self::HostKey => "host-key",
        }
    }
}

/// The failures without a status code, for [`Failure::of_msg`].
const ALL: [Failure; 17] = [
    Failure::LoginNeeded,
    Failure::LoginFailed,
    Failure::Checksum,
    Failure::Dns,
    Failure::Refused,
    Failure::Unreachable,
    Failure::Timeout,
    Failure::Tls,
    Failure::ConnectionLost,
    Failure::NotFound,
    Failure::Forbidden,
    Failure::Gone,
    Failure::DiskFull,
    Failure::PermissionDenied,
    Failure::Changed,
    Failure::Redirects,
    Failure::HostKey,
];

/// Reasons older versions saved word for word, and their ids now.
const SAVED: [(&str, &str); 8] = [
    ("already downloaded", DUPLICATE),
    ("flagged by the virus scanner", INFECTED),
    ("login needed", LOGIN_NEEDED),
    ("login failed", LOGIN_FAILED),
    ("key passphrase needed", KEY_PASSPHRASE_NEEDED),
    ("checksum mismatch", CHECKSUM_MISMATCH),
    ("BitTorrent isn't available", NO_TORRENTS),
    (crate::NO_YTDLP, "ytdlp-missing"),
];

impl Msg {
    /// A download that failed with `error`: a common reason by its id (the error's words in
    /// `error`), else the error's words as they are.
    pub fn failure(error: &(dyn Error + 'static)) -> Self {
        let words = describe(error);
        match Failure::of_error(error) {
            Some(f) => f.msg().with("error", words),
            None => Self::text(words),
        }
    }

    /// A failure reason given as text: one older versions saved, or an error's words from a
    /// library that only has words. Common reasons get their id; the rest stay as they are.
    pub fn failure_text(reason: &str) -> Self {
        if let Some((_, id)) = SAVED.iter().find(|(text, _)| *text == reason) {
            return Self::new(id);
        }
        if let Some(msg) = Self::media_failure_text(reason) {
            return msg;
        }
        match Failure::of(reason) {
            Some(f) => f.msg().with("error", reason),
            None => Self::text(reason),
        }
    }

    /// A video download's failure as older versions saved it (`haul_media::Error`'s words):
    /// the message the host makes of that error now.
    fn media_failure_text(reason: &str) -> Option<Self> {
        if reason.starts_with("this video is DRM-protected (") {
            return Some(Self::new("ytdlp-drm"));
        }
        if let Some(error) = reason.strip_prefix("ffmpeg failed: ") {
            return Some(Self::new("download-ffmpeg-failed").with("error", error));
        }
        if let Some(what) = reason.strip_suffix(" needs ffmpeg, which isn't installed") {
            return Some(Self::new("download-needs-ffmpeg").with("what", what));
        }
        reason.starts_with("yt-dlp: ").then(|| Self::from_ytdlp(reason))
    }

    /// Saved by an older version as text: read again as [`Msg::failure_text`].
    #[must_use]
    pub fn upgraded(self) -> Self {
        match (self.id.as_str(), self.arg("text")) {
            (crate::msg::TEXT, Some(text)) => Self::failure_text(text),
            _ => self,
        }
    }
}

/// An error and its causes on one line, e.g. "tcp connect error: Connection refused (os error 111)":
/// the words kept with a failure, which [`Failure::of`] reads.
pub fn describe(error: &dyn Error) -> String {
    let mut out = error.to_string();
    let mut cause = error.source();
    while let Some(e) = cause {
        let text = e.to_string();
        if !out.contains(&text) {
            out.push_str(": ");
            out.push_str(&text);
        }
        cause = e.source();
    }
    out
}

/// The status code after `prefix`, e.g. 404 in "server returned http 404".
fn status(text: &str, prefix: &str) -> Option<u16> {
    let rest = &text[text.find(prefix)? + prefix.len()..];
    rest.get(..3)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use std::{fmt, io};

    use super::*;

    #[derive(Debug)]
    struct Wrapped(&'static str, io::Error);

    impl fmt::Display for Wrapped {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.0)
        }
    }

    impl Error for Wrapped {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            Some(&self.1)
        }
    }

    #[test]
    fn describes_the_cause_chain() {
        let refused = Wrapped("tcp connect error", io::Error::from_raw_os_error(111));
        let outer = io::Error::other(refused);
        let text = describe(&outer);
        assert!(text.starts_with("tcp connect error: "), "{text}");
        assert_eq!(Failure::of(&text), Some(Failure::Refused));
        assert_eq!(describe(&io::Error::other("plain")), "plain");
    }

    #[test]
    fn io_kinds_come_before_words() {
        let full = Wrapped("writing", io::Error::from(io::ErrorKind::StorageFull));
        assert_eq!(Failure::of_error(&full), Some(Failure::DiskFull));
        let m = Msg::failure(&full);
        assert_eq!(
            (m.id.as_str(), m.arg("error")),
            ("download-disk-full", Some("writing: no storage space"))
        );
        let refused = io::Error::other(Wrapped("tcp connect error", io::Error::from_raw_os_error(111)));
        assert_eq!(Msg::failure(&refused).id, "download-refused");
        let odd = Msg::failure(&io::Error::other("something odd"));
        assert_eq!(odd, Msg::text("something odd"));
    }

    #[test]
    fn messages_name_their_failure() {
        for f in ALL.into_iter().chain([Failure::Server(502), Failure::Status(418), Failure::Throttled(429)])
        {
            assert_eq!(Failure::of_msg(&f.msg()), Some(f), "{f:?}");
            assert!(crate::msg::english(f.id()).is_some(), "{} isn't in the table", f.id());
        }
        assert_eq!(Failure::Server(503).msg().render_en(), "Server error (HTTP 503)");
        assert_eq!(Failure::of_msg(&Msg::text("x")), None);
    }

    #[test]
    fn reasons_saved_as_text_read_as_messages() {
        let saved = |text: &str| {
            let m: Msg = serde_json::from_str(&serde_json::to_string(text).unwrap()).unwrap();
            m.upgraded()
        };
        assert_eq!(saved("login needed"), Msg::new(LOGIN_NEEDED));
        assert_eq!(saved("already downloaded"), Msg::new(DUPLICATE));
        assert_eq!(saved("key passphrase needed"), Msg::new(KEY_PASSPHRASE_NEEDED));
        assert_eq!(saved("BitTorrent isn't available"), Msg::new(NO_TORRENTS));
        let dns = saved("dns error: failed to lookup address information");
        assert_eq!((dns.id.as_str(), dns.arg("error").is_some()), ("download-dns", true));
        let throttled = saved("server is rate limiting (HTTP 429)");
        assert_eq!(throttled.render_en(), "The server is limiting downloads (HTTP 429)");
        assert_eq!(saved("something odd"), Msg::text("something odd"));
        // Already a message: kept.
        assert_eq!(Msg::new(DUPLICATE).upgraded(), Msg::new(DUPLICATE));
        for (_, id) in SAVED {
            assert!(crate::msg::english(id).is_some(), "{id} isn't in the table");
        }
    }

    #[test]
    fn recognises_common_reasons() {
        let cases = [
            ("server returned HTTP 401", Failure::LoginNeeded),
            ("server returned HTTP 404", Failure::NotFound),
            ("server returned HTTP 403", Failure::Forbidden),
            ("server returned HTTP 410", Failure::Gone),
            ("server returned HTTP 503", Failure::Server(503)),
            ("server returned HTTP 418", Failure::Status(418)),
            ("server is rate limiting (HTTP 429)", Failure::Throttled(429)),
            ("dns error: failed to lookup address information: Name or service not known", Failure::Dns),
            ("example.org has no address", Failure::Dns),
            ("tcp connect error: Connection refused (os error 111)", Failure::Refused),
            ("tcp connect error: Network is unreachable (os error 101)", Failure::Unreachable),
            ("connecting timed out", Failure::Timeout),
            ("no data received for too long", Failure::Timeout),
            ("invalid peer certificate: UnknownIssuer", Failure::Tls),
            ("TLS setup: no ciphers", Failure::Tls),
            ("disk: No space left on device (os error 28)", Failure::DiskFull),
            ("disk: Permission denied (os error 13)", Failure::PermissionDenied),
            ("connection closed", Failure::ConnectionLost),
            ("remote file changed", Failure::Changed),
            ("too many redirects", Failure::Redirects),
            ("sftp.example.org is not a known host (key SHA256:x)", Failure::HostKey),
        ];
        for (reason, want) in cases {
            assert_eq!(Failure::of(reason), Some(want), "{reason}");
        }
        assert_eq!(Failure::of("something odd"), None);
        assert_eq!(Failure::of("(os error 51)"), None);
        assert_eq!(Failure::Server(502).code(), "server-error");
    }
}
