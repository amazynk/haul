//! HTTP Basic and Digest (RFC 7617, RFC 7616) logins. The scheme is learned from the first
//! 401 and then sent up front on every request to the same origin.

use std::{
    fmt::Write as _,
    hash::{BuildHasher as _, RandomState},
    sync::{Mutex, PoisonError},
};

use base64::Engine as _;
use digest::Digest as _;
use haul_types::Credentials;
use http::{HeaderMap, HeaderValue, header};
use url::{Origin, Position, Url};

#[derive(Debug)]
pub(crate) struct Auth {
    credentials: Option<Credentials>,
    /// Credentials only ever go to the origin they were given for, not to redirect targets.
    origin: Origin,
    scheme: Mutex<Option<Scheme>>,
}

#[derive(Debug, Clone)]
enum Scheme {
    Basic(HeaderValue),
    Digest(Challenge),
}

#[derive(Debug, Clone)]
struct Challenge {
    realm: String,
    nonce: String,
    opaque: Option<String>,
    qop: bool,
    algo: Algo,
    /// Requests sent with this nonce.
    count: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Algo {
    Md5,
    Md5Sess,
    Sha256,
    Sha256Sess,
}

impl Auth {
    pub(crate) fn new(credentials: Option<Credentials>, url: &Url) -> Self {
        Self { credentials, origin: url.origin(), scheme: Mutex::new(None) }
    }

    /// A scheme was learned, so requests to the origin already carry credentials.
    pub(crate) fn header_known(&self) -> bool {
        self.scheme.lock().unwrap_or_else(PoisonError::into_inner).is_some()
    }

    pub(crate) fn same_origin(&self, url: &Url) -> bool {
        self.origin == url.origin()
    }

    /// The `Authorization` value for a GET of `url`, once a scheme is known.
    pub(crate) fn header(&self, url: &Url) -> Option<HeaderValue> {
        let creds = self.credentials.as_ref().filter(|_| self.same_origin(url))?;
        let mut scheme = self.scheme.lock().unwrap_or_else(PoisonError::into_inner);
        match scheme.as_mut()? {
            Scheme::Basic(value) => Some(value.clone()),
            Scheme::Digest(challenge) => {
                challenge.count += 1;
                let uri = &url[Position::BeforePath..Position::AfterQuery];
                HeaderValue::try_from(challenge.respond(creds, "GET", uri)).ok()
            }
        }
    }

    /// Learns from a 401; true if the request is worth sending again with credentials.
    /// `sent` is whether the refused request already carried them.
    pub(crate) fn refused(&self, headers: &HeaderMap, url: &Url, sent: bool) -> bool {
        let Some(creds) = self.credentials.as_ref().filter(|_| self.same_origin(url)) else {
            return false;
        };
        let offers = headers.get_all(header::WWW_AUTHENTICATE).iter().filter_map(|v| v.to_str().ok());
        let (mut basic, mut digest) = (None, None);
        for offer in offers {
            let (name, params) = offer.trim().split_once(' ').unwrap_or((offer.trim(), ""));
            if name.eq_ignore_ascii_case("basic") {
                basic = Some(basic_value(creds));
            } else if name.eq_ignore_ascii_case("digest")
                && let Some(c) = Challenge::parse(params)
            {
                // Prefer the strongest digest a server offers.
                if digest.as_ref().is_none_or(|d: &(Challenge, bool)| c.algo.strength() > d.0.algo.strength())
                {
                    digest =
                        Some((c, param(params, "stale").is_some_and(|s| s.eq_ignore_ascii_case("true"))));
                }
            }
        }
        let mut scheme = self.scheme.lock().unwrap_or_else(PoisonError::into_inner);
        match (digest, basic) {
            // A stale nonce isn't a wrong password.
            (Some((c, stale)), _) if !sent || stale => *scheme = Some(Scheme::Digest(c)),
            (None, Some(value)) if !sent => *scheme = Some(Scheme::Basic(value)),
            _ => return false,
        }
        true
    }
}

fn basic_value(creds: &Credentials) -> HeaderValue {
    let token =
        base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", creds.user, creds.password));
    let mut value = HeaderValue::try_from(format!("Basic {token}")).unwrap_or(HeaderValue::from_static(""));
    value.set_sensitive(true);
    value
}

impl Algo {
    fn parse(name: Option<&str>) -> Option<Self> {
        match name.map(str::to_ascii_uppercase).as_deref() {
            None | Some("MD5") => Some(Self::Md5),
            Some("MD5-SESS") => Some(Self::Md5Sess),
            Some("SHA-256") => Some(Self::Sha256),
            Some("SHA-256-SESS") => Some(Self::Sha256Sess),
            _ => None,
        }
    }

    fn strength(self) -> u8 {
        match self {
            Self::Md5 | Self::Md5Sess => 0,
            Self::Sha256 | Self::Sha256Sess => 1,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Md5 => "MD5",
            Self::Md5Sess => "MD5-sess",
            Self::Sha256 => "SHA-256",
            Self::Sha256Sess => "SHA-256-sess",
        }
    }

    fn hash(self, text: &str) -> String {
        let bytes = match self {
            Self::Md5 | Self::Md5Sess => md5::Md5::digest(text.as_bytes()).to_vec(),
            Self::Sha256 | Self::Sha256Sess => sha2::Sha256::digest(text.as_bytes()).to_vec(),
        };
        bytes.iter().fold(String::new(), |mut hex, b| {
            let _ = write!(hex, "{b:02x}");
            hex
        })
    }
}

impl Challenge {
    fn parse(params: &str) -> Option<Self> {
        let qop = param(params, "qop");
        // Without `auth` among the offered qops, only the legacy RFC 2069 form is possible.
        let qop = match qop {
            Some(q) if q.split(',').any(|q| q.trim() == "auth") => true,
            Some(_) => return None,
            None => false,
        };
        Some(Self {
            realm: param(params, "realm").unwrap_or_default(),
            nonce: param(params, "nonce")?,
            opaque: param(params, "opaque"),
            qop,
            algo: Algo::parse(param(params, "algorithm").as_deref())?,
            count: 0,
        })
    }

    fn respond(&self, creds: &Credentials, method: &str, uri: &str) -> String {
        let h = |s: &str| self.algo.hash(s);
        let cnonce = format!("{:016x}", RandomState::new().hash_one(self.count));
        let nc = format!("{:08x}", self.count);
        let mut ha1 = h(&format!("{}:{}:{}", creds.user, self.realm, creds.password));
        if matches!(self.algo, Algo::Md5Sess | Algo::Sha256Sess) {
            ha1 = h(&format!("{ha1}:{}:{cnonce}", self.nonce));
        }
        let ha2 = h(&format!("{method}:{uri}"));
        let response = if self.qop {
            h(&format!("{ha1}:{}:{nc}:{cnonce}:auth:{ha2}", self.nonce))
        } else {
            h(&format!("{ha1}:{}:{ha2}", self.nonce))
        };
        let quote = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
        let mut out = format!(
            "Digest username=\"{}\", realm=\"{}\", nonce=\"{}\", uri=\"{}\", algorithm={}, response=\"{response}\"",
            quote(&creds.user),
            quote(&self.realm),
            quote(&self.nonce),
            quote(uri),
            self.algo.name(),
        );
        if self.qop {
            let _ = write!(out, ", qop=auth, nc={nc}, cnonce=\"{cnonce}\"");
        }
        if let Some(opaque) = &self.opaque {
            let _ = write!(out, ", opaque=\"{}\"", quote(opaque));
        }
        out
    }
}

/// A parameter of a challenge: `name=token` or `name="quoted, string"`.
fn param(params: &str, name: &str) -> Option<String> {
    let mut rest = params;
    while !rest.is_empty() {
        rest = rest.trim_start_matches([',', ' ', '\t']);
        let (key, after) = rest.split_once('=')?;
        let after = after.trim_start();
        let (value, next) = if let Some(quoted) = after.strip_prefix('"') {
            let mut value = String::new();
            let mut chars = quoted.char_indices();
            let mut end = quoted.len();
            while let Some((i, c)) = chars.next() {
                match c {
                    '\\' => value.extend(chars.next().map(|(_, c)| c)),
                    '"' => {
                        end = i + 1;
                        break;
                    }
                    c => value.push(c),
                }
            }
            (value, &quoted[end..])
        } else {
            let end = after.find(',').unwrap_or(after.len());
            (after[..end].trim().to_owned(), &after[end..])
        };
        if key.trim().eq_ignore_ascii_case(name) {
            return Some(value);
        }
        rest = next;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_quoted_params() {
        let p = r#"realm="a, b", qop="auth,auth-int", nonce=xyz, opaque="q\"t""#;
        assert_eq!(param(p, "realm").as_deref(), Some("a, b"));
        assert_eq!(param(p, "qop").as_deref(), Some("auth,auth-int"));
        assert_eq!(param(p, "nonce").as_deref(), Some("xyz"));
        assert_eq!(param(p, "opaque").as_deref(), Some("q\"t"));
        assert_eq!(param(p, "stale"), None);
    }

    #[test]
    fn rfc_7616_example() {
        // RFC 7616 §3.9.1, with its fixed cnonce substituted in.
        let c = Challenge::parse(
            r#"realm="http-auth@example.org", qop="auth, auth-int", algorithm=MD5, nonce="7ypf/xlj9XXwfDPEoM4URrv/xwf94BcCAzFZH4GiTo0v", opaque="FQhe/qaU925kfnzjCev0ciny7QMkPqMAFRtzCUYo5tdS""#,
        )
        .unwrap();
        let creds = Credentials::new("Mufasa", "Circle of Life");
        let ha1 = c.algo.hash("Mufasa:http-auth@example.org:Circle of Life");
        let ha2 = c.algo.hash("GET:/dir/index.html");
        let response = c.algo.hash(&format!(
            "{ha1}:{}:00000001:f2/wE4q74E6zIJEtWaHKaf5wv/H5QzzpXusqGemxURZJ:auth:{ha2}",
            c.nonce
        ));
        assert_eq!(response, "8ca523f5e9506fed4657c9700eebdbec");
        let header = Challenge { count: 1, ..c }.respond(&creds, "GET", "/dir/index.html");
        assert!(header.starts_with("Digest username=\"Mufasa\""), "{header}");
        assert!(header.contains("nc=00000001") && header.contains("opaque="), "{header}");
    }

    #[test]
    fn only_to_the_same_origin() {
        let url = Url::parse("https://a.example/x").unwrap();
        let auth = Auth::new(Some(Credentials::new("u", "p")), &url);
        let mut h = HeaderMap::new();
        h.insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Basic realm=\"r\""));
        assert!(!auth.refused(&h, &Url::parse("https://b.example/x").unwrap(), false));
        assert!(auth.refused(&h, &url, false));
        assert_eq!(auth.header(&url).unwrap(), "Basic dTpw");
        assert!(auth.header(&Url::parse("https://b.example/x").unwrap()).is_none());
        // Refused again with the password: it's wrong.
        assert!(!auth.refused(&h, &url, true));
    }
}
