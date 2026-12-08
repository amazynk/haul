use haul_ipc::AddRequest;

use crate::{Collector, non_empty};

/// IDM's own key; its downloads are the numbered subkeys.
const IDM_KEY: &str = r"software\downloadmanager\";

pub(super) fn is_reg(text: &str) -> bool {
    let first = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
    first == "REGEDIT4" || first.starts_with("Windows Registry Editor Version")
}

/// A `.reg` export of `HKCU\Software\DownloadManager`. Each download key holds `Url0` (more
/// `UrlN` values are taken as mirrors), `FileName`, `LocalFileName` and request headers.
pub(super) fn parse(text: &str, out: &mut Collector) {
    for (key, values) in keys(text) {
        let Some(at) = key.to_ascii_lowercase().find(IDM_KEY) else { continue };
        let sub = &key[at + IDM_KEY.len()..];
        let get =
            |name: &str| values.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str());
        let mut urls: Vec<(u32, &str)> = values
            .iter()
            .filter_map(|(n, v)| {
                let n = n.get(..3).filter(|p| p.eq_ignore_ascii_case("url")).and(n.get(3..))?;
                Some((if n.is_empty() { 0 } else { n.parse().ok()? }, v.as_str()))
            })
            .collect();
        if urls.is_empty() {
            if sub.chars().all(|c| c.is_ascii_digit()) && !values.is_empty() {
                out.skip();
            }
            continue;
        }
        urls.sort_by_key(|(n, _)| *n);
        let local = get("LocalFileName").map(windows_split);
        let mut headers = Vec::new();
        for (names, header) in [
            (&["Referer", "Referrer"][..], "Referer"),
            (&["Cookie", "Cookies"], "Cookie"),
            (&["UserAgent", "User-Agent"], "User-Agent"),
        ] {
            if let Some(value) = names.iter().find_map(|n| non_empty(get(n))) {
                headers.push((header.to_owned(), value.to_owned()));
            }
        }
        out.push(AddRequest {
            url: urls[0].1.trim().to_owned(),
            mirrors: urls[1..].iter().map(|(_, u)| u.trim().to_owned()).collect(),
            name: non_empty(get("FileName")).or(local.and_then(|l| l.1)).map(str::to_owned),
            dir: local.and_then(|l| l.0).map(Into::into),
            headers,
            ..AddRequest::default()
        });
    }
}

/// `C:\dir\file.zip` into its folder and file name.
fn windows_split(path: &str) -> (Option<&str>, Option<&str>) {
    match path.trim().rsplit_once(['\\', '/']) {
        Some((dir, name)) => (non_empty(Some(dir)), non_empty(Some(name))),
        None => (None, non_empty(Some(path))),
    }
}

/// Keys in file order with their string values; other value types are left out.
fn keys(text: &str) -> Vec<(String, Vec<(String, String)>)> {
    let mut keys: Vec<(String, Vec<(String, String)>)> = Vec::new();
    for line in logical_lines(text) {
        let line = line.trim();
        if let Some(key) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            keys.push((key.to_owned(), Vec::new()));
        } else if let Some((name, value)) = value_line(line)
            && let Some((_, values)) = keys.last_mut()
        {
            values.push((name, value));
        }
    }
    keys
}

/// Joins values continued with a trailing backslash.
fn logical_lines(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut pending = String::new();
    for line in text.lines() {
        let line = if pending.is_empty() { line } else { line.trim_start() };
        // Only hex data wraps; a string ending in `\` still ends with its closing quote.
        if let Some(start) = line.trim_end().strip_suffix('\\') {
            pending.push_str(start);
        } else {
            pending.push_str(line);
            lines.push(std::mem::take(&mut pending));
        }
    }
    if !pending.is_empty() {
        lines.push(pending);
    }
    lines
}

/// `"name"="text"` or `"name"=hex(1|2):..` (UTF-16LE).
fn value_line(line: &str) -> Option<(String, String)> {
    let (name, rest) = quoted(line.strip_prefix('"')?)?;
    let rest = rest.strip_prefix('=')?;
    let value = if let Some(text) = rest.strip_prefix('"') {
        quoted(text)?.0
    } else {
        let hex = rest.strip_prefix("hex(1):").or_else(|| rest.strip_prefix("hex(2):"))?;
        utf16_hex(hex)?
    };
    Some((name, value))
}

/// The rest of a quoted string with `\\` and `\"` escapes, and what follows it.
fn quoted(text: &str) -> Option<(String, &str)> {
    let mut out = String::new();
    let mut chars = text.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' => out.push(chars.next()?.1),
            '"' => return Some((out, &text[i + 1..])),
            c => out.push(c),
        }
    }
    None
}

fn utf16_hex(hex: &str) -> Option<String> {
    let bytes = hex
        .split(',')
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(|b| u8::from_str_radix(b, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    let units = bytes.as_chunks::<2>().0.iter().map(|&pair| u16::from_le_bytes(pair));
    let text: String = char::decode_utf16(units).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)).collect();
    Some(text.trim_end_matches('\0').to_owned())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::utf16_hex;
    use crate::{Format, parse};

    const REG: &str = include_str!("../tests/fixtures/idm.reg");

    #[test]
    fn idm_registry_export() {
        let import = parse(REG, Some("idm.reg")).unwrap();
        assert_eq!(import.format, Format::Idm);
        let urls: Vec<_> = import.requests.iter().map(|r| r.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://cdn.example.com/files/setup.exe",
                "https://example.org/v/clip.mp4",
                "ftp://ftp.example.net/pub/big.iso"
            ]
        );
        assert_eq!(import.skipped, 1, "the key without a usable URL");
        let setup = &import.requests[0];
        assert_eq!(setup.name.as_deref(), Some("setup.exe"));
        assert_eq!(setup.dir.as_deref(), Some(Path::new(r"C:\Users\Me\Downloads\Programs")));
        assert_eq!(
            setup.headers,
            [
                ("Referer".to_owned(), "https://example.com/download?id=1".to_owned()),
                ("Cookie".to_owned(), "sid=\"x\"; lang=en".to_owned())
            ]
        );
        assert_eq!(setup.mirrors, ["https://mirror.example.com/files/setup.exe"]);
        let clip = &import.requests[1];
        assert_eq!(clip.name.as_deref(), Some("clip ü.mp4"), "from LocalFileName, in hex(2)");
        assert_eq!(clip.dir.as_deref(), Some(Path::new(r"D:\Video")));
        assert!(import.requests.iter().all(|r| r.paused));
    }

    #[test]
    fn utf16_hex_values() {
        assert_eq!(utf16_hex("41,00,e9,00,00,00").as_deref(), Some("Aé"));
        assert_eq!(utf16_hex("zz"), None);
    }

    #[test]
    fn utf16_reg_file_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("export.reg");
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend(REG.encode_utf16().flat_map(u16::to_le_bytes));
        std::fs::write(&path, bytes).unwrap();
        let import = crate::read_file(&path).unwrap();
        assert_eq!((import.format, import.requests.len()), (Format::Idm, 3));
    }
}
