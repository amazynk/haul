use serde_json::Value;

use crate::{Collector, Error};

pub(super) fn parse(text: &str, out: &mut Collector) -> Result<(), Error> {
    if text.trim_start().starts_with(['[', '{']) {
        parse_json(text, out)
    } else {
        parse_properties(text, out);
        Ok(())
    }
}

fn parse_json(text: &str, out: &mut Collector) -> Result<(), Error> {
    let jobs = match serde_json::from_str(text)? {
        Value::Array(jobs) => jobs,
        job => vec![job],
    };
    for job in &jobs {
        match field(job, "text") {
            Some(text) => out.add_text(text, field(job, "downloadFolder"), field(job, "filename"), &[]),
            None => out.skip(),
        }
    }
    Ok(())
}

fn field<'a>(job: &'a Value, name: &str) -> Option<&'a str> {
    job.as_object()?.iter().find(|(key, _)| key.eq_ignore_ascii_case(name))?.1.as_str()
}

/// Jobs are separated by blank lines or by a repeated `text=`.
fn parse_properties(text: &str, out: &mut Collector) {
    let mut job = Job::default();
    for line in text.lines().map(str::trim) {
        if line.is_empty() {
            job.flush(out);
            continue;
        }
        if line.starts_with(['#', '!']) {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = unescape(value.trim());
        match key.trim().to_ascii_lowercase().as_str() {
            "text" => {
                if job.text.is_some() {
                    job.flush(out);
                }
                job.text = Some(value);
            }
            "downloadfolder" => job.dir = Some(value),
            "filename" => job.name = Some(value),
            _ => {}
        }
        job.started = true;
    }
    job.flush(out);
}

#[derive(Debug, Default)]
struct Job {
    started: bool,
    text: Option<String>,
    dir: Option<String>,
    name: Option<String>,
}

impl Job {
    fn flush(&mut self, out: &mut Collector) {
        let job = std::mem::take(self);
        match job.text {
            Some(text) => out.add_text(&text, job.dir.as_deref(), job.name.as_deref(), &[]),
            None if job.started => out.skip(),
            None => {}
        }
    }
}

/// Java properties escapes: `http\://` and `\n` between links.
fn unescape(value: &str) -> String {
    let mut unescaped = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            unescaped.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => unescaped.push('\n'),
            Some('t') => unescaped.push('\t'),
            Some(other) => unescaped.push(other),
            None => {}
        }
    }
    unescaped
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::{Error, Format, parse};

    fn urls(import: &crate::Import) -> Vec<&str> {
        import.requests.iter().map(|r| r.url.as_str()).collect()
    }

    #[test]
    fn crawljob_properties_multiple_jobs() {
        let text = "\
# folder watch job
text=https://host.example/a.rar https://host.example/b.rar
packageName=Holiday
downloadFolder=C:\\\\Users\\\\me\\\\Downloads\\\\Holiday
enabled=TRUE
autoStart=TRUE

text=http\\://other.example/c.zip
filename=c.zip
text=https://third.example/d.7z\\nhttps://third.example/e.7z

packageName=no links here
";
        let import = parse(text, Some("job.crawljob")).unwrap();
        assert_eq!(import.format, Format::Crawljob);
        assert_eq!(
            urls(&import),
            [
                "https://host.example/a.rar",
                "https://host.example/b.rar",
                "http://other.example/c.zip",
                "https://third.example/d.7z",
                "https://third.example/e.7z",
            ]
        );
        assert_eq!(import.requests[0].dir.as_deref(), Some(Path::new("C:\\Users\\me\\Downloads\\Holiday")));
        assert_eq!(import.requests[1].dir, import.requests[0].dir);
        assert_eq!(import.requests[2].dir, None);
        assert_eq!(import.requests[2].name.as_deref(), Some("c.zip"));
        assert_eq!(import.requests[0].name, None);
        assert_eq!(import.skipped, 1);
    }

    #[test]
    fn crawljob_json_array() {
        let text = r#"[
            {"text": "https://a.example/1.zip\nhttps://a.example/2.zip", "downloadFolder": "/data/in", "filename": "x.zip", "autoStart": "TRUE"},
            {"text": "https://a.example/1.zip"},
            {"packageName": "empty"},
            {"text": "see you"}
        ]"#;
        let import = parse(text, Some("links.crawljob")).unwrap();
        assert_eq!(urls(&import), ["https://a.example/1.zip", "https://a.example/2.zip"]);
        assert!(import.requests.iter().all(|r| r.dir.as_deref() == Some(Path::new("/data/in"))));
        assert_eq!(import.skipped, 2);
        assert!(import.requests.iter().all(|r| r.name.is_none()));
    }

    #[test]
    fn crawljob_json_single_object_without_extension() {
        let text = r#"{"text": "magnet:?xt=urn:btih:abc", "downloadFolder": "/t", "filename": "linux.iso"}"#;
        let import = parse(text, None).unwrap();
        assert_eq!(import.format, Format::Crawljob);
        assert_eq!(import.requests[0].name.as_deref(), Some("linux.iso"));
        assert_eq!(urls(&import), ["magnet:?xt=urn:btih:abc"]);
    }

    #[test]
    fn crawljob_malformed_json_is_an_error() {
        assert!(matches!(parse("[{\"text\": ", Some("a.crawljob")), Err(Error::Json(_))));
    }
}
