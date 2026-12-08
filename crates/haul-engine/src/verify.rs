//! Whole-file checksums, computed in order just behind the download so that verifying adds
//! almost nothing at the end.

use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
};

use digest::Digest as _;
use haul_types::{Checksum, HashAlgo};
use tokio::task::{JoinHandle, spawn_blocking};

/// Bytes read back per step; what a step reads is usually still in the page cache.
const STEP: u64 = 64 << 20;
const READ: usize = 1 << 20;

#[derive(Debug, Clone)]
pub(crate) enum Hasher {
    Md5(md5::Md5),
    Sha1(sha1::Sha1),
    Sha256(sha2::Sha256),
    Sha512(sha2::Sha512),
}

impl Hasher {
    pub(crate) fn new(algo: HashAlgo) -> Self {
        match algo {
            HashAlgo::Md5 => Self::Md5(md5::Md5::new()),
            HashAlgo::Sha1 => Self::Sha1(sha1::Sha1::new()),
            HashAlgo::Sha256 => Self::Sha256(sha2::Sha256::new()),
            HashAlgo::Sha512 => Self::Sha512(sha2::Sha512::new()),
        }
    }

    pub(crate) fn update(&mut self, data: &[u8]) {
        match self {
            Self::Md5(h) => h.update(data),
            Self::Sha1(h) => h.update(data),
            Self::Sha256(h) => h.update(data),
            Self::Sha512(h) => h.update(data),
        }
    }

    pub(crate) fn finish(self) -> Vec<u8> {
        match self {
            Self::Md5(h) => h.finalize().to_vec(),
            Self::Sha1(h) => h.finalize().to_vec(),
            Self::Sha256(h) => h.finalize().to_vec(),
            Self::Sha512(h) => h.finalize().to_vec(),
        }
    }
}

/// Hashes a part file from the start, following the contiguous written prefix.
#[derive(Debug)]
pub(crate) struct Frontier {
    expected: Checksum,
    part: PathBuf,
    /// Hasher and the offset it has reached, unless a step is running.
    idle: Option<(Hasher, u64)>,
    step: Option<JoinHandle<io::Result<(Hasher, u64)>>>,
}

impl Frontier {
    pub(crate) fn new(expected: Checksum, part: &Path) -> Self {
        let idle = Some((Hasher::new(expected.algo), 0));
        Self { expected, part: part.to_owned(), idle, step: None }
    }

    /// Starts hashing up to `written` if enough is waiting and no step is running.
    pub(crate) async fn advance(&mut self, written: u64) -> io::Result<()> {
        if self.step.as_ref().is_some_and(JoinHandle::is_finished) {
            self.collect().await?;
        }
        let Some((_, at)) = &self.idle else { return Ok(()) };
        if written.saturating_sub(*at) < READ as u64 {
            return Ok(());
        }
        let (hasher, at) = self.idle.take().ok_or_else(|| io::Error::other("hasher missing"))?;
        let part = self.part.clone();
        let to = written.min(at + STEP);
        self.step = Some(spawn_blocking(move || hash_range(&part, hasher, at, to)));
        Ok(())
    }

    /// Hashes the rest up to `size` and compares; the part file must hold every byte.
    pub(crate) async fn finish(mut self, size: u64) -> io::Result<bool> {
        self.collect().await?;
        let (hasher, at) = self.idle.take().ok_or_else(|| io::Error::other("hasher missing"))?;
        let part = self.part.clone();
        let (hasher, _) = spawn_blocking(move || hash_range(&part, hasher, at, size)).await??;
        Ok(self.expected.matches(&hasher.finish()))
    }

    async fn collect(&mut self) -> io::Result<()> {
        if let Some(step) = self.step.take() {
            self.idle = Some(step.await??);
        }
        Ok(())
    }
}

fn hash_range(part: &Path, mut hasher: Hasher, from: u64, to: u64) -> io::Result<(Hasher, u64)> {
    let file = File::open(part)?;
    let mut buf = vec![0; READ];
    let mut at = from;
    while at < to {
        let n = usize::try_from(to - at).map_or(READ, |left| left.min(READ));
        read_exact_at(&file, &mut buf[..n], at)?;
        hasher.update(&buf[..n]);
        at += n as u64;
    }
    Ok((hasher, at))
}

cfg_select! {
    unix => {
        pub(crate) fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
            std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
        }
    }
    windows => {
        pub(crate) fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
            use std::os::windows::fs::FileExt;
            while !buf.is_empty() {
                match file.seek_read(buf, offset)? {
                    0 => return Err(io::ErrorKind::UnexpectedEof.into()),
                    n => {
                        buf = &mut buf[n..];
                        offset += n as u64;
                    }
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn follows_the_written_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("x.haulpart");
        let data: Vec<u8> = (0..3_000_000_u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&part, &data).unwrap();
        let mut h = Hasher::new(HashAlgo::Sha256);
        h.update(&data);
        let expected = Checksum::from_bytes(HashAlgo::Sha256, &h.finish()).unwrap();

        let mut frontier = Frontier::new(expected.clone(), &part);
        frontier.advance(1_500_000).await.unwrap();
        frontier.advance(2_000_000).await.unwrap();
        assert!(frontier.finish(3_000_000).await.unwrap());

        let wrong = Checksum::new(HashAlgo::Sha256, &"0".repeat(64)).unwrap();
        assert!(!Frontier::new(wrong, &part).finish(3_000_000).await.unwrap());
    }

    #[test]
    fn known_digests() {
        let hex = |algo| {
            let mut h = Hasher::new(algo);
            h.update(b"abc");
            Checksum::from_bytes(algo, &h.finish()).unwrap().hex
        };
        assert_eq!(hex(HashAlgo::Md5), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(hex(HashAlgo::Sha1), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(hex(HashAlgo::Sha256), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
