use std::time::{Duration, SystemTime};

use base64::Engine as _;
use haul_engine::Validator;
use haul_types::{ByteRange, Checksum, HashAlgo};
use http::{HeaderMap, HeaderValue, header};

/// Parses `bytes start-end/total`; `total` is `None` for `*`.
pub(crate) fn content_range(headers: &HeaderMap) -> Option<(Option<ByteRange>, Option<u64>)> {
    let value = headers.get(header::CONTENT_RANGE)?.to_str().ok()?;
    let (span, total) = value.strip_prefix("bytes ")?.split_once('/')?;
    let total = if total == "*" { None } else { Some(total.parse().ok()?) };
    let range = match span.split_once('-') {
        Some((start, end)) => {
            let (start, end): (u64, u64) = (start.parse().ok()?, end.parse().ok()?);
            Some(ByteRange::new(start, end.checked_add(1)?)?)
        }
        None if span == "*" => None,
        None => return None,
    };
    Some((range, total))
}

pub(crate) fn content_length(headers: &HeaderMap) -> Option<u64> {
    headers.get(header::CONTENT_LENGTH)?.to_str().ok()?.parse().ok()
}

/// A strong `ETag` if present, else `Last-Modified`. Weak `ETag`s can't be used with `If-Range`.
pub(crate) fn validator(headers: &HeaderMap) -> Option<Validator> {
    let text = |name| headers.get(name).and_then(|v: &HeaderValue| v.to_str().ok()).map(str::to_owned);
    text(header::ETAG)
        .filter(|etag| !etag.starts_with("W/"))
        .map(Validator::ETag)
        .or_else(|| text(header::LAST_MODIFIED).map(Validator::LastModified))
}

pub(crate) fn validator_value(validator: &Validator) -> Option<HeaderValue> {
    let (Validator::ETag(v) | Validator::LastModified(v)) = validator;
    HeaderValue::from_str(v).ok()
}

/// The strongest whole-file digest in `Repr-Digest` (RFC 9530) or `Digest` (RFC 3230).
pub(crate) fn digest(headers: &HeaderMap) -> Option<Checksum> {
    let b64 = |v: &str| base64::engine::general_purpose::STANDARD.decode(v.trim()).ok();
    let repr =
        headers.get_all("repr-digest").iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(','));
    let repr = repr.filter_map(|item| {
        let (algo, value) = item.split_once('=')?;
        Some((HashAlgo::from_name(algo)?, b64(value.trim().strip_prefix(':')?.strip_suffix(':')?)?))
    });
    let legacy = headers.get_all("digest").iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(','));
    let legacy = legacy.filter_map(|item| {
        let (algo, value) = item.split_once('=')?;
        Some((HashAlgo::from_name(algo)?, b64(value)?))
    });
    repr.chain(legacy)
        .filter_map(|(algo, bytes)| Checksum::from_bytes(algo, &bytes).ok())
        .max_by_key(|c| c.algo.strength())
}

/// How long the server asked us to wait, from seconds or an HTTP date; capped at a day.
pub(crate) fn retry_after(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    let value = headers.get(header::RETRY_AFTER)?.to_str().ok()?.trim();
    let wait = match value.parse::<u64>() {
        Ok(secs) => Duration::from_secs(secs),
        Err(_) => httpdate::parse_http_date(value).ok()?.duration_since(now).unwrap_or_default(),
    };
    Some(wait.min(Duration::from_hours(24)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(name: header::HeaderName, value: &'static str) -> HeaderMap {
        HeaderMap::from_iter([(name, HeaderValue::from_static(value))])
    }

    #[test]
    fn parses_content_range() {
        let r = |s, e| ByteRange::new(s, e);
        assert_eq!(
            content_range(&with(header::CONTENT_RANGE, "bytes 0-0/1234")),
            Some((r(0, 1), Some(1234)))
        );
        assert_eq!(content_range(&with(header::CONTENT_RANGE, "bytes 10-19/*")), Some((r(10, 20), None)));
        assert_eq!(content_range(&with(header::CONTENT_RANGE, "bytes */500")), Some((None, Some(500))));
        assert_eq!(content_range(&with(header::CONTENT_RANGE, "items 0-1/2")), None);
    }

    #[test]
    fn prefers_strong_etag() {
        let mut h = with(header::ETAG, "W/\"weak\"");
        h.insert(header::LAST_MODIFIED, HeaderValue::from_static("Tue, 01 Jan 2030 00:00:00 GMT"));
        assert!(matches!(validator(&h), Some(Validator::LastModified(_))));
        h.insert(header::ETAG, HeaderValue::from_static("\"strong\""));
        assert_eq!(validator(&h), Some(Validator::ETag("\"strong\"".into())));
    }

    #[test]
    fn parses_digests() {
        let sha = "LCa0a2j/xo/5m0U8HTBBNBNCLXBkg7+g+YpeiGJm564=";
        let h = with(
            header::HeaderName::from_static("repr-digest"),
            "sha-256=:LCa0a2j/xo/5m0U8HTBBNBNCLXBkg7+g+YpeiGJm564=:, unixsum=:AAA=:",
        );
        let c = digest(&h).unwrap();
        assert_eq!(c.algo, HashAlgo::Sha256);
        assert_eq!(c.hex, "2c26b46b68ffc68ff99b453c1d30413413422d706483bfa0f98a5e886266e7ae");
        let h = with(
            header::HeaderName::from_static("digest"),
            "MD5=rL0Y20zC+Fzt72VPzMSk2A==, SHA-256=LCa0a2j/xo/5m0U8HTBBNBNCLXBkg7+g+YpeiGJm564=",
        );
        assert_eq!(digest(&h).unwrap().algo, HashAlgo::Sha256);
        assert!(sha.len() > 1);
        assert_eq!(digest(&with(header::HeaderName::from_static("digest"), "crc32c=AAAA")), None);
    }

    #[test]
    fn parses_retry_after() {
        let now = httpdate::parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT").unwrap();
        let at = |v| retry_after(&with(header::RETRY_AFTER, v), now);
        assert_eq!(at("120"), Some(Duration::from_secs(120)));
        assert_eq!(at("Sun, 06 Nov 1994 08:50:07 GMT"), Some(Duration::from_secs(30)));
        assert_eq!(at("Sun, 06 Nov 1994 08:00:00 GMT"), Some(Duration::ZERO));
        assert_eq!(at("soon"), None);
    }
}
