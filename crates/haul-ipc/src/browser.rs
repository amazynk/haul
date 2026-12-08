//! Matching a fresh browser link to a failed HTTP download.

use haul_types::{TaskId, link_key};

use crate::{AddRequest, Kind, State, TaskView};

/// The failed transfer a new browser link can resume using the browser’s filename, site and size.
pub fn stale_browser_task(request: &AddRequest, size: Option<u64>, tasks: &[TaskView]) -> Option<TaskId> {
    if request.media.is_some() {
        return None;
    }
    let name = request.name.clone().or_else(|| url_name(&request.url))?;
    let host = site(&request.url)?;
    let key = link_key(&request.url);
    tasks
        .iter()
        .filter(|t| t.kind == Kind::Http && matches!(t.state, State::Failed(_)))
        // The very same link is simply retried by the host.
        .filter(|t| link_key(&t.url) != key)
        .filter(|t| t.name.clone().or_else(|| url_name(&t.url)).as_deref() == Some(name.as_str()))
        .filter(|t| site(&t.url).as_deref() == Some(host.as_str()))
        .filter(|t| match (t.size, size) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        })
        .max_by_key(|t| t.added_at)
        .map(|t| t.id)
}

fn url_name(link: &str) -> Option<String> {
    let url = url::Url::parse(link).ok()?;
    let last = url.path_segments()?.next_back().filter(|s| !s.is_empty())?;
    Some(percent_decode(last))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok());
        match (bytes[i], hex.and_then(|h| u8::from_str_radix(h, 16).ok())) {
            (b'%', Some(b)) => {
                out.push(b);
                i += 3;
            }
            (b, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The registrable part of the host, roughly: CDNs hand out fresh links on sibling hosts.
fn site(link: &str) -> Option<String> {
    let url = url::Url::parse(link).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    if url.host().is_some_and(|h| !matches!(h, url::Host::Domain(_))) {
        return Some(host);
    }
    let labels: Vec<_> = host.trim_end_matches('.').rsplitn(3, '.').collect();
    Some(match labels.as_slice() {
        [tld, name, ..] => format!("{name}.{tld}"),
        _ => host,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sites_and_names() {
        assert_eq!(site("https://a.b.Example.com/x").as_deref(), Some("example.com"));
        assert_eq!(site("http://127.0.0.1:8080/x").as_deref(), Some("127.0.0.1"));
        assert_eq!(site("http://localhost/x").as_deref(), Some("localhost"));
        assert_eq!(url_name("https://h/d/My%20File.iso?x=1").as_deref(), Some("My File.iso"));
        assert_eq!(url_name("https://h/").as_deref(), None);
    }
}
