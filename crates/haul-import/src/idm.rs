use crate::Collector;

/// Entries are wrapped in `<` and `>` lines: the URL, then `name: value` lines.
pub(super) fn parse(text: &str, out: &mut Collector) {
    let mut entry: Option<Vec<&str>> = None;
    for line in text.lines().map(str::trim) {
        match line {
            "<" => {
                if let Some(lines) = entry.replace(Vec::new()) {
                    add(&lines, out);
                }
            }
            ">" => {
                if let Some(lines) = entry.take() {
                    add(&lines, out);
                }
            }
            _ => {
                if let Some(lines) = entry.as_mut() {
                    lines.push(line);
                }
            }
        }
    }
    if let Some(lines) = entry {
        add(&lines, out);
    }
}

fn add(lines: &[&str], out: &mut Collector) {
    let mut lines = lines.iter().filter(|l| !l.is_empty());
    let Some(url) = lines.next() else {
        out.skip();
        return;
    };
    let mut headers = Vec::new();
    let (mut user, mut password, mut name) = (None, None, None);
    for line in lines {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match key.trim().to_ascii_lowercase().as_str() {
            "referer" => headers.push(("Referer".to_owned(), value.to_owned())),
            "cookie" => headers.push(("Cookie".to_owned(), value.to_owned())),
            "user-agent" => headers.push(("User-Agent".to_owned(), value.to_owned())),
            "username" => user = Some(value),
            "password" => password = Some(value),
            "filename" => name = Some(value),
            _ => {}
        }
    }
    if let Some(user) = user {
        let credentials = format!("{user}:{}", password.unwrap_or_default());
        headers.push(("Authorization".to_owned(), format!("Basic {}", base64(credentials.as_bytes()))));
    }
    out.add(url, None, name, headers);
}

fn base64(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let byte = |i: usize| u32::from(chunk.get(i).copied().unwrap_or(0));
        let group = (byte(0) << 16) | (byte(1) << 8) | byte(2);
        for i in 0..4 {
            if i <= chunk.len() {
                encoded.push(char::from(ALPHABET[(group >> (18 - 6 * i)) as usize & 63]));
            } else {
                encoded.push('=');
            }
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::base64;
    use crate::{Format, parse};

    const EF2: &str = "<\r
https://files.example.com/setup.exe\r
referer: https://example.com/download\r
cookie: session=abc; theme=dark\r
User-Agent: Mozilla/5.0 (Windows NT 10.0; Win64; x64)\r
filename: setup.exe\r
>\r
<\r
https://private.example.com/report.pdf\r
username: Aladdin\r
password: open sesame\r
>\r
<\r
>\r
<\r
https://files.example.com/setup.exe\r
>\r
";

    fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
        headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }

    #[test]
    fn idm_ef2_with_headers() {
        let import = parse(EF2, Some("export.ef2")).unwrap();
        assert_eq!(import.format, Format::Idm);
        assert_eq!(import.requests.len(), 2);
        assert_eq!(import.skipped, 1);
        let first = &import.requests[0];
        assert_eq!(first.url, "https://files.example.com/setup.exe");
        assert_eq!(header(&first.headers, "Referer"), Some("https://example.com/download"));
        assert_eq!(header(&first.headers, "Cookie"), Some("session=abc; theme=dark"));
        assert_eq!(header(&first.headers, "User-Agent"), Some("Mozilla/5.0 (Windows NT 10.0; Win64; x64)"));
        assert_eq!(first.headers.len(), 3);
        assert_eq!(first.name.as_deref(), Some("setup.exe"));
    }

    #[test]
    fn idm_ef2_credentials_become_basic_auth() {
        let import = parse(EF2, Some("export.ef2")).unwrap();
        let second = &import.requests[1];
        assert_eq!(header(&second.headers, "Authorization"), Some("Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ=="));
    }

    #[test]
    fn base64_padding() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foob"), "Zm9vYg==");
    }
}
