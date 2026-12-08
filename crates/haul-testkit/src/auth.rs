//! Server side of HTTP Basic and Digest (RFC 7616, MD5, `qop=auth`) logins.

use base64::Engine as _;
use digest::Digest as _;
use http::{HeaderValue, Request, header};

const NONCE: &str = "haul-testkit-nonce";
const REALM: &str = "haul";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Scheme {
    #[default]
    Basic,
    Digest,
}

/// A login the server insists on.
#[derive(Debug, Clone, Default)]
pub struct Login {
    pub user: String,
    pub password: String,
    pub scheme: Scheme,
}

impl Login {
    pub fn new(scheme: Scheme, user: &str, password: &str) -> Self {
        Self { user: user.into(), password: password.into(), scheme }
    }

    pub(crate) fn challenge(&self) -> HeaderValue {
        let text = match self.scheme {
            Scheme::Basic => format!("Basic realm=\"{REALM}\""),
            Scheme::Digest => {
                format!(
                    "Digest realm=\"{REALM}\", qop=\"auth\", algorithm=MD5, nonce=\"{NONCE}\", opaque=\"op\""
                )
            }
        };
        HeaderValue::try_from(text).unwrap_or(HeaderValue::from_static("Basic"))
    }

    pub(crate) fn allows<B>(&self, req: &Request<B>) -> bool {
        let Some(value) = req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) else {
            return false;
        };
        match self.scheme {
            Scheme::Basic => value.strip_prefix("Basic ").is_some_and(|b64| {
                base64::engine::general_purpose::STANDARD.decode(b64.trim()).ok()
                    == Some(format!("{}:{}", self.user, self.password).into_bytes())
            }),
            Scheme::Digest => value.strip_prefix("Digest ").is_some_and(|params| self.digest_ok(req, params)),
        }
    }

    fn digest_ok<B>(&self, req: &Request<B>, params: &str) -> bool {
        let get = |name: &str| param(params, name);
        let (Some(user), Some(nonce), Some(uri), Some(response)) =
            (get("username"), get("nonce"), get("uri"), get("response"))
        else {
            return false;
        };
        let (nc, cnonce, qop) =
            (get("nc").unwrap_or_default(), get("cnonce").unwrap_or_default(), get("qop"));
        if user != self.user || nonce != NONCE || qop.as_deref() != Some("auth") {
            return false;
        }
        let ha1 = md5_hex(&format!("{}:{REALM}:{}", self.user, self.password));
        let ha2 = md5_hex(&format!("{}:{uri}", req.method()));
        response == md5_hex(&format!("{ha1}:{nonce}:{nc}:{cnonce}:auth:{ha2}"))
    }
}

fn md5_hex(text: &str) -> String {
    use std::fmt::Write as _;
    md5::Md5::digest(text.as_bytes()).iter().fold(String::new(), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    })
}

/// A `name=value` or `name="value"` parameter of an auth header.
fn param(params: &str, name: &str) -> Option<String> {
    params.split(',').find_map(|part| {
        let (k, v) = part.trim().split_once('=')?;
        (k.trim().eq_ignore_ascii_case(name)).then(|| v.trim().trim_matches('"').to_owned())
    })
}
