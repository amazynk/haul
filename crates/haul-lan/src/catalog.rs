use std::{
    collections::HashMap,
    ops::Range,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use haul_engine::Validator;
use haul_types::Checksum;
use serde::{Deserialize, Serialize};

/// Identifies a shared file within one instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ShareId(pub u64);

/// A file this instance offers to paired peers: finished, or still downloading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shared {
    /// Where it was downloaded from.
    pub url: String,
    pub size: u64,
    pub validator: Option<Validator>,
    pub checksum: Option<Checksum>,
    pub name: Option<String>,
    /// The finished file, or the partial one while downloading.
    pub path: PathBuf,
    /// Byte ranges on disk, sorted; the whole file once finished.
    pub have: Vec<Range<u64>>,
}

/// What a peer asks for: a file matched by checksum, or by URL with its size and validator.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Query {
    pub url: String,
    pub size: Option<u64>,
    pub validator: Option<Validator>,
    pub checksum: Option<Checksum>,
}

/// A peer's answer: it has (some of) the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offer {
    pub id: ShareId,
    pub size: u64,
    pub validator: Option<Validator>,
    pub checksum: Option<Checksum>,
    pub name: Option<String>,
    pub have: Vec<Range<u64>>,
}

impl Offer {
    pub fn complete(&self) -> bool {
        covered(&self.have, 0, self.size) == self.size
    }
}

/// The files this instance shares; the host keeps it up to date.
#[derive(Debug, Clone, Default)]
pub struct Catalog(Arc<Mutex<Inner>>);

#[derive(Debug, Default)]
struct Inner {
    next: u64,
    files: HashMap<ShareId, Shared>,
}

impl Catalog {
    pub fn share(&self, mut file: Shared) -> ShareId {
        file.have = normalise(file.have, file.size);
        let mut inner = self.lock();
        inner.next += 1;
        let id = ShareId(inner.next);
        inner.files.insert(id, file);
        id
    }

    /// New progress, and the file's new path if it moved (e.g. renamed when finished).
    pub fn update(&self, id: ShareId, path: Option<PathBuf>, have: Vec<Range<u64>>) {
        if let Some(file) = self.lock().files.get_mut(&id) {
            if let Some(path) = path {
                file.path = path;
            }
            file.have = normalise(have, file.size);
        }
    }

    pub fn complete(&self, id: ShareId, path: PathBuf) {
        let size = self.lock().files.get(&id).map(|f| f.size);
        if let Some(size) = size {
            self.update(id, Some(path), std::iter::once(0..size).collect());
        }
    }

    pub fn remove(&self, id: ShareId) {
        self.lock().files.remove(&id);
    }

    pub fn len(&self) -> usize {
        self.lock().files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn find(&self, query: &Query) -> Option<Offer> {
        let inner = self.lock();
        let (id, file) = inner
            .files
            .iter()
            .filter(|(_, f)| matches(f, query))
            .max_by_key(|(id, f)| (covered(&f.have, 0, f.size), std::cmp::Reverse(id.0)))?;
        Some(Offer {
            id: *id,
            size: file.size,
            validator: file.validator.clone(),
            checksum: file.checksum.clone(),
            name: file.name.clone(),
            have: file.have.clone(),
        })
    }

    pub(crate) fn get(&self, id: ShareId) -> Option<Shared> {
        self.lock().files.get(&id).cloned()
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A known hash decides on its own; otherwise the URL, size and validator must all agree, and a
/// file without a validator only matches on a known size.
fn matches(file: &Shared, query: &Query) -> bool {
    if let (Some(a), Some(b)) = (&file.checksum, &query.checksum)
        && a.algo == b.algo
    {
        return a.hex == b.hex;
    }
    if normalise_url(&file.url) != normalise_url(&query.url) || query.size.is_some_and(|s| s != file.size) {
        return false;
    }
    match (&file.validator, &query.validator) {
        (Some(a), Some(b)) => a == b,
        (None, None) => query.size.is_some(),
        _ => false,
    }
}

/// Bytes in `start..end` that are available contiguously from `start`.
pub(crate) fn available(have: &[Range<u64>], start: u64, end: u64) -> u64 {
    have.iter()
        .find(|r| r.start <= start && start < r.end)
        .map_or(0, |r| r.end.min(end).saturating_sub(start))
}

fn covered(have: &[Range<u64>], start: u64, end: u64) -> u64 {
    have.iter().map(|r| r.end.min(end).saturating_sub(r.start.max(start))).sum()
}

/// Sorted, merged, clipped to the file and without empty ranges.
fn normalise(mut have: Vec<Range<u64>>, size: u64) -> Vec<Range<u64>> {
    for r in &mut have {
        r.end = r.end.min(size);
    }
    have.retain(|r| r.start < r.end);
    have.sort_by_key(|r| r.start);
    let mut out: Vec<Range<u64>> = Vec::with_capacity(have.len());
    for r in have {
        match out.last_mut() {
            Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
            _ => out.push(r),
        }
    }
    out
}

/// Compares URLs the way a server would: scheme and host case, default ports, fragments and
/// tracking parameters don't matter.
pub fn normalise_url(url: &str) -> String {
    let Ok(mut parsed) = url::Url::parse(url.trim()) else {
        return url.trim().to_owned();
    };
    parsed.set_fragment(None);
    let kept: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| !k.starts_with("utm_") && !matches!(&**k, "fbclid" | "gclid"))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if parsed.query().is_some() {
        if kept.is_empty() {
            parsed.set_query(None);
        } else {
            parsed.query_pairs_mut().clear().extend_pairs(kept);
        }
    }
    parsed.into()
}

#[cfg(test)]
#[allow(clippy::single_range_in_vec_init, reason = "ranges a file has")]
mod tests {
    use haul_types::HashAlgo;

    use super::*;

    fn file(url: &str, validator: Option<&str>, have: Vec<Range<u64>>) -> Shared {
        Shared {
            url: url.into(),
            size: 100,
            validator: validator.map(|v| Validator::ETag(v.into())),
            checksum: None,
            name: None,
            path: "/x".into(),
            have,
        }
    }

    fn query(url: &str, size: Option<u64>, validator: Option<&str>) -> Query {
        Query {
            url: url.into(),
            size,
            validator: validator.map(|v| Validator::ETag(v.into())),
            checksum: None,
        }
    }

    #[test]
    fn url_size_and_validator_must_agree() {
        let catalog = Catalog::default();
        catalog.share(file("HTTPS://Example.com:443/a.iso?utm_source=x#top", Some("\"v1\""), vec![0..100]));
        assert!(catalog.find(&query("https://example.com/a.iso", Some(100), Some("\"v1\""))).is_some());
        assert!(catalog.find(&query("https://example.com/a.iso", None, Some("\"v1\""))).is_some());
        assert!(catalog.find(&query("https://example.com/a.iso", Some(100), Some("\"v2\""))).is_none());
        assert!(catalog.find(&query("https://example.com/a.iso", Some(99), Some("\"v1\""))).is_none());
        assert!(catalog.find(&query("https://example.com/a.iso", Some(100), None)).is_none());
        assert!(catalog.find(&query("https://example.com/b.iso", Some(100), Some("\"v1\""))).is_none());

        catalog.share(file("https://example.com/n", None, vec![0..100]));
        assert!(catalog.find(&query("https://example.com/n", Some(100), None)).is_some());
        assert!(
            catalog.find(&query("https://example.com/n", None, None)).is_none(),
            "nothing to check against"
        );
    }

    #[test]
    fn checksum_matches_any_url() {
        let catalog = Catalog::default();
        let sum = Checksum::new(HashAlgo::Sha256, &"ab".repeat(32)).unwrap();
        let mut shared = file("https://a.example/x", None, vec![0..100]);
        shared.checksum = Some(sum.clone());
        catalog.share(shared);
        let mut q = query("https://b.example/y", None, None);
        q.checksum = Some(sum);
        assert!(catalog.find(&q).is_some());
        q.checksum = Some(Checksum::new(HashAlgo::Sha256, &"cd".repeat(32)).unwrap());
        assert!(catalog.find(&q).is_none(), "a different hash never matches");
    }

    #[test]
    fn prefers_the_most_complete_copy_and_tracks_progress() {
        let catalog = Catalog::default();
        let partial =
            catalog.share(file("https://a.example/x", Some("e"), vec![50..60, 0..10, 5..20, 90..200]));
        let offer = catalog.find(&query("https://a.example/x", Some(100), Some("e"))).unwrap();
        assert_eq!(offer.have, [0..20, 50..60, 90..100]);
        assert!(!offer.complete());
        let full = catalog.share(file("https://a.example/x", Some("e"), vec![0..100]));
        assert_eq!(catalog.find(&query("https://a.example/x", Some(100), Some("e"))).unwrap().id, full);
        catalog.remove(full);
        catalog.complete(partial, "/done".into());
        let offer = catalog.find(&query("https://a.example/x", Some(100), Some("e"))).unwrap();
        assert!(offer.complete());
        assert_eq!(catalog.get(partial).unwrap().path, PathBuf::from("/done"));
    }

    #[test]
    fn available_is_contiguous_from_start() {
        let have = [0..20, 50..60];
        assert_eq!(available(&have, 0, 100), 20);
        assert_eq!(available(&have, 10, 15), 5);
        assert_eq!(available(&have, 20, 30), 0);
        assert_eq!(available(&have, 55, 100), 5);
    }
}
