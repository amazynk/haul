/// The links in a text list (one per line, or several separated by spaces), in order and
/// without repeats. Lines starting with `#` are comments; indented lines are aria2 input-file
/// options and are skipped too.
pub fn parse_links(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        if line.starts_with([' ', '\t']) || line.trim_start().starts_with('#') {
            continue;
        }
        // aria2 lists mirrors of one file on a line separated by tabs; each is a link here.
        for token in line.split_whitespace() {
            if is_link(token) && !out.iter().any(|l| l == token) {
                out.push(token.to_owned());
            }
        }
    }
    out
}

fn is_link(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    lower.starts_with("magnet:?")
        || ["http://", "https://", "ftp://", "ftps://", "sftp://"].iter().any(|s| lower.starts_with(s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_lists() {
        let text = "# my list\nhttps://a.example/1.iso\n\n  dir=/tmp\nftp://b.example/2 https://a.example/1.iso\nnot a link\nmagnet:?xt=urn:btih:abc\r\n";
        assert_eq!(
            parse_links(text),
            ["https://a.example/1.iso", "ftp://b.example/2", "magnet:?xt=urn:btih:abc"]
        );
        assert_eq!(parse_links(""), Vec::<String>::new());
    }
}
