use std::borrow::Cow;

use haul_engine::SourceError;
use haul_types::Credentials;
use percent_encoding::percent_decode_str;
use url::{Host, Url};

/// The parts of an `ftp://`, `ftps://` or `sftp://` URL a session needs.
#[derive(Debug, Clone)]
pub(crate) struct Location {
    pub(crate) scheme: String,
    pub(crate) host: String,
    pub(crate) port: u16,
    /// Decoded path as given in the URL, including its leading slash.
    pub(crate) path: String,
    pub(crate) filename: Option<String>,
    pub(crate) login: Option<Credentials>,
    /// The URL without its password, for display and journals.
    pub(crate) public: String,
}

impl Location {
    pub(crate) fn parse(url: &str, schemes: &[&str], default_port: u16) -> Result<Self, SourceError> {
        let mut url = Url::parse(url).map_err(|e| SourceError::Protocol(format!("invalid URL: {e}")))?;
        if !schemes.contains(&url.scheme()) {
            return Err(SourceError::Protocol(format!("unsupported scheme: {}", url.scheme())));
        }
        let host = match url.host() {
            Some(Host::Domain(d)) => d.to_owned(),
            Some(Host::Ipv4(ip)) => ip.to_string(),
            Some(Host::Ipv6(ip)) => ip.to_string(),
            None => return Err(SourceError::Protocol("URL has no host".to_owned())),
        };
        let path = decode(url.path()).into_owned();
        if path.trim_end_matches('/').is_empty() {
            return Err(SourceError::Protocol("URL names no file".to_owned()));
        }
        let filename = url
            .path_segments()
            .and_then(|mut s| s.next_back())
            .map(|s| decode(s).into_owned())
            .filter(|s| !s.is_empty());
        let login = (!url.username().is_empty())
            .then(|| Credentials::new(decode(url.username()), url.password().map_or_default(decode)));
        let _ = url.set_password(None);
        Ok(Self {
            scheme: url.scheme().to_owned(),
            port: url.port().unwrap_or(default_port),
            host,
            path,
            filename,
            login,
            public: url.into(),
        })
    }
}

fn decode(s: &str) -> Cow<'_, str> {
    percent_decode_str(s).decode_utf8_lossy()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn decodes_userinfo_path_and_filename() {
        let l = Location::parse("ftp://us%40er:p%3Ass@[::1]:2121/a%20b/c%25d.bin", &["ftp"], 21).unwrap();
        assert_eq!(l.host, "::1");
        assert_eq!(l.port, 2121);
        assert_eq!(l.path, "/a b/c%d.bin");
        assert_eq!(l.filename.as_deref(), Some("c%d.bin"));
        let login = l.login.unwrap();
        assert_eq!((login.user.as_str(), login.password.as_str()), ("us@er", "p:ss"));
        assert_eq!(l.public, "ftp://us%40er@[::1]:2121/a%20b/c%25d.bin");
    }

    #[test]
    fn rejects_other_schemes_and_bare_hosts() {
        assert!(Location::parse("http://h/f", &["ftp"], 21).is_err());
        assert!(Location::parse("ftp://h/", &["ftp"], 21).is_err());
        let l = Location::parse("sftp://h/f", &["sftp"], 22).unwrap();
        assert_eq!(l.port, 22);
        assert!(l.login.is_none());
    }
}
