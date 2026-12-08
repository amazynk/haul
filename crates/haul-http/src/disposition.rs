use percent_encoding::percent_decode_str;

/// Filename from a `Content-Disposition` header (RFC 6266), preferring the RFC 5987 `filename*` form.
pub(crate) fn from_header(header: &str) -> Option<String> {
    let params = params(header);
    let extended = params.iter().find(|(k, _)| k == "filename*").and_then(|(_, v)| decode_ext(v));
    let plain = || params.iter().find(|(k, _)| k == "filename").map(|(_, v)| v.clone());
    extended.or_else(plain).and_then(|name| sanitize(&name))
}

/// Last path segment of a URL path.
pub(crate) fn from_path(path: &str) -> Option<String> {
    let segment = path.rsplit('/').next()?;
    sanitize(&percent_decode_str(segment).decode_utf8_lossy())
}

/// Keeps only the final path component and rejects names that aren't files.
fn sanitize(name: &str) -> Option<String> {
    let base = name.rsplit(['/', '\\']).next()?.trim();
    (!base.is_empty() && base != "." && base != "..").then(|| base.to_owned())
}

/// `charset'lang'percent-encoded`; only UTF-8 and ISO-8859-1 are meaningful in practice.
fn decode_ext(value: &str) -> Option<String> {
    let mut parts = value.splitn(3, '\'');
    let charset = parts.next()?.to_ascii_lowercase();
    let encoded = parts.nth(1)?;
    let bytes: Vec<u8> = percent_decode_str(encoded).collect();
    match charset.as_str() {
        "utf-8" => String::from_utf8(bytes).ok(),
        "iso-8859-1" => Some(bytes.into_iter().map(char::from).collect()),
        _ => None,
    }
}

/// `type; key=value; key="quoted; value"` → lowercase keys with unquoted values.
fn params(header: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut chars = header.chars().peekable();
    while chars.peek().is_some() {
        let mut key = String::new();
        let mut has_value = false;
        for c in chars.by_ref() {
            match c {
                '=' => has_value = true,
                ';' => {}
                c => {
                    key.push(c);
                    continue;
                }
            }
            break;
        }
        let key = key.trim().to_ascii_lowercase();
        if !has_value {
            continue;
        }
        while chars.peek() == Some(&' ') {
            chars.next();
        }
        let value = if chars.peek() == Some(&'"') {
            chars.next();
            let mut value = String::new();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => value.extend(chars.next()),
                    '"' => break,
                    c => value.push(c),
                }
            }
            chars.by_ref().take_while(|&c| c != ';').for_each(drop);
            value
        } else {
            chars.by_ref().take_while(|&c| c != ';').collect::<String>().trim().to_owned()
        };
        if !key.is_empty() {
            out.push((key, value));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_and_quoted() {
        assert_eq!(from_header("attachment; filename=a.zip").as_deref(), Some("a.zip"));
        assert_eq!(
            from_header(r#"attachment; filename="my; \"file\".iso""#).as_deref(),
            Some(r#"my; "file".iso"#)
        );
    }

    #[test]
    fn extended_wins() {
        let h = r#"attachment; filename="fallback.txt"; filename*=UTF-8''%E2%82%AC%20rates.txt"#;
        assert_eq!(from_header(h).as_deref(), Some("€ rates.txt"));
    }

    #[test]
    fn strips_paths() {
        assert_eq!(from_header(r#"attachment; filename="../../etc/passwd""#).as_deref(), Some("passwd"));
        assert_eq!(from_header(r#"attachment; filename="..""#), None);
        assert_eq!(from_header("inline"), None);
    }

    #[test]
    fn url_path() {
        assert_eq!(from_path("/dl/My%20File.tar.gz").as_deref(), Some("My File.tar.gz"));
        assert_eq!(from_path("/dir/"), None);
    }
}
