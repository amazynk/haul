//! Per-piece hashes (e.g. from a Metalink), checked as each piece lands on disk so a bad mirror's
//! bytes are found and fetched again instead of failing the whole file at the end.

use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use haul_types::{ByteRange, Checksum, RangeSet};
use tokio::task::{JoinHandle, spawn_blocking};

use crate::verify::{Hasher, read_exact_at};

/// Bytes hashed per step.
const BATCH: u64 = 64 << 20;
/// A piece that fails this often isn't going to come right.
const MAX_FAILURES: u8 = 3;

/// Hashes of consecutive pieces: piece `i` covers `[i × length, (i + 1) × length)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pieces {
    pub length: u64,
    pub hashes: Vec<Checksum>,
}

impl Pieces {
    fn range(&self, i: usize, size: u64) -> Option<ByteRange> {
        let start = self.length.checked_mul(i as u64)?;
        ByteRange::new(start, start.saturating_add(self.length).min(size))
    }

    /// The hashes cover a file of `size` bytes exactly.
    fn fits(&self, size: u64) -> bool {
        self.length > 0 && size.div_ceil(self.length) == self.hashes.len() as u64
    }
}

type Step = JoinHandle<io::Result<Vec<(usize, bool)>>>;

/// Checks pieces of one part file as they're written.
#[derive(Debug)]
pub(crate) struct PieceCheck {
    pieces: Arc<Pieces>,
    part: PathBuf,
    size: u64,
    verified: Vec<bool>,
    failures: Vec<u8>,
    /// Pieces being hashed.
    running: Option<(Vec<usize>, Step)>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum PieceError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("piece {0} keeps failing verification")]
    Hopeless(usize),
}

impl PieceCheck {
    /// `None` when the hashes don't describe a file of this size.
    pub(crate) fn new(pieces: Pieces, part: &Path, size: u64) -> Option<Self> {
        if !pieces.fits(size) {
            tracing::warn!(
                size,
                length = pieces.length,
                count = pieces.hashes.len(),
                "piece hashes don't fit"
            );
            return None;
        }
        let n = pieces.hashes.len();
        Some(Self {
            pieces: Arc::new(pieces),
            part: part.to_owned(),
            size,
            verified: vec![false; n],
            failures: vec![0; n],
            running: None,
        })
    }

    /// End of the verified prefix of the file.
    pub(crate) fn verified_end(&self) -> u64 {
        let n = self.verified.iter().take_while(|v| **v).count();
        if n == self.verified.len() { self.size } else { self.pieces.length * n as u64 }
    }

    pub(crate) fn complete(&self) -> bool {
        self.verified.iter().all(|v| *v)
    }

    /// Collects a finished step and starts the next on written, unchecked pieces. Returns the
    /// ranges that failed, which must be fetched again.
    pub(crate) async fn advance(&mut self, written: &RangeSet) -> Result<Vec<ByteRange>, PieceError> {
        let mut bad = Vec::new();
        if self.running.as_ref().is_some_and(|(_, step)| step.is_finished()) {
            bad = self.collect().await?;
        }
        if self.running.is_none() {
            self.start(written, &bad);
        }
        Ok(bad)
    }

    /// Checks every remaining piece; `written` must cover the whole file.
    pub(crate) async fn finish(&mut self, written: &RangeSet) -> Result<Vec<ByteRange>, PieceError> {
        let mut bad = self.collect().await?;
        while !self.complete() {
            self.start(written, &bad);
            if self.running.is_none() {
                break;
            }
            bad.extend(self.collect().await?);
        }
        Ok(bad)
    }

    fn start(&mut self, written: &RangeSet, skip: &[ByteRange]) {
        let mut batch = Vec::new();
        let mut bytes = 0;
        for i in (0..self.verified.len()).filter(|&i| !self.verified[i]) {
            let Some(range) = self.pieces.range(i, self.size) else { continue };
            if written.contiguous_end(range.start()) < range.end() || skip.contains(&range) {
                continue;
            }
            batch.push(i);
            bytes += range.len();
            if bytes >= BATCH {
                break;
            }
        }
        if batch.is_empty() {
            return;
        }
        let (pieces, part, size, todo) =
            (Arc::clone(&self.pieces), self.part.clone(), self.size, batch.clone());
        let step = spawn_blocking(move || check(&pieces, &part, size, &todo));
        self.running = Some((batch, step));
    }

    async fn collect(&mut self) -> Result<Vec<ByteRange>, PieceError> {
        let Some((_, step)) = self.running.take() else { return Ok(Vec::new()) };
        let results = step.await.map_err(io::Error::other)??;
        let mut bad = Vec::new();
        for (i, ok) in results {
            if ok {
                self.verified[i] = true;
                continue;
            }
            self.failures[i] += 1;
            tracing::warn!(piece = i, attempt = self.failures[i], "piece failed verification");
            if self.failures[i] >= MAX_FAILURES {
                return Err(PieceError::Hopeless(i));
            }
            bad.extend(self.pieces.range(i, self.size));
        }
        Ok(bad)
    }
}

fn check(pieces: &Pieces, part: &Path, size: u64, todo: &[usize]) -> io::Result<Vec<(usize, bool)>> {
    let file = File::open(part)?;
    let mut buf = Vec::new();
    let mut results = Vec::with_capacity(todo.len());
    for &i in todo {
        let (Some(range), Some(expected)) = (pieces.range(i, size), pieces.hashes.get(i)) else { continue };
        buf.resize(usize::try_from(range.len()).map_err(io::Error::other)?, 0);
        read_exact_at(&file, &mut buf, range.start())?;
        let mut hasher = Hasher::new(expected.algo);
        hasher.update(&buf);
        results.push((i, expected.matches(&hasher.finish())));
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use haul_types::HashAlgo;

    use super::*;

    fn sha1(data: &[u8]) -> Checksum {
        let mut h = Hasher::new(HashAlgo::Sha1);
        h.update(data);
        Checksum::from_bytes(HashAlgo::Sha1, &h.finish()).unwrap()
    }

    #[tokio::test]
    async fn finds_bad_pieces_as_they_land() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("x.haulpart");
        let good: Vec<u8> = (0..10_u8).collect();
        let pieces = Pieces { length: 4, hashes: good.chunks(4).map(sha1).collect() };
        let mut disk = good.clone();
        disk[5] ^= 1;
        std::fs::write(&part, &disk).unwrap();

        let mut check = PieceCheck::new(pieces.clone(), &part, 10).unwrap();
        let mut written = RangeSet::new();
        written.insert(ByteRange::new(0, 8).unwrap());
        assert_eq!(check.advance(&written).await.unwrap(), []);
        let bad = check.finish(&written).await.unwrap();
        assert_eq!(bad, [ByteRange::new(4, 8).unwrap()]);
        assert_eq!(check.verified_end(), 4);

        std::fs::write(&part, &good).unwrap();
        written.insert(ByteRange::new(8, 10).unwrap());
        assert_eq!(check.finish(&written).await.unwrap(), []);
        assert!(check.complete());
        assert_eq!(check.verified_end(), 10);
        assert!(PieceCheck::new(pieces, &part, 13).is_none(), "hashes for another size");
    }

    #[tokio::test]
    async fn gives_up_on_a_piece_that_never_matches() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("x.haulpart");
        std::fs::write(&part, b"abcd").unwrap();
        let mut check = PieceCheck::new(Pieces { length: 4, hashes: vec![sha1(b"abce")] }, &part, 4).unwrap();
        let mut written = RangeSet::new();
        written.insert(ByteRange::up_to(4));
        for _ in 0..2 {
            assert_eq!(check.finish(&written).await.unwrap().len(), 1);
        }
        assert!(matches!(check.finish(&written).await, Err(PieceError::Hopeless(0))));
    }
}
