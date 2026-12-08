use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HashAlgo {
    Md5,
    Sha1,
    Sha256,
    Sha512,
}

impl HashAlgo {
    pub const ALL: [Self; 4] = [Self::Md5, Self::Sha1, Self::Sha256, Self::Sha512];

    /// Digest length in bytes.
    pub fn digest_len(self) -> usize {
        match self {
            Self::Md5 => 16,
            Self::Sha1 => 20,
            Self::Sha256 => 32,
            Self::Sha512 => 64,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Md5 => "md5",
            Self::Sha1 => "sha1",
            Self::Sha256 => "sha256",
            Self::Sha512 => "sha512",
        }
    }

    /// Accepts the spellings used by CLIs, Metalink (`sha-256`) and HTTP digests (`SHA-256`).
    pub fn from_name(name: &str) -> Option<Self> {
        let name = name.trim().to_ascii_lowercase().replace(['-', '_'], "");
        Self::ALL.into_iter().find(|a| a.name() == name)
    }

    /// Stronger algorithms rank higher.
    pub fn strength(self) -> u8 {
        match self {
            Self::Md5 => 0,
            Self::Sha1 => 1,
            Self::Sha256 => 2,
            Self::Sha512 => 3,
        }
    }
}

/// An expected digest of a whole file.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Checksum {
    pub algo: HashAlgo,
    /// Lowercase hex.
    pub hex: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("expected `algo:hex` with algo md5, sha1, sha256 or sha512, or a bare hex digest")]
pub struct BadChecksum;

impl Checksum {
    pub fn new(algo: HashAlgo, hex: &str) -> Result<Self, BadChecksum> {
        let hex = hex.trim().to_ascii_lowercase();
        let valid = hex.len() == algo.digest_len() * 2 && hex.bytes().all(|b| b.is_ascii_hexdigit());
        if valid { Ok(Self { algo, hex }) } else { Err(BadChecksum) }
    }

    pub fn from_bytes(algo: HashAlgo, digest: &[u8]) -> Result<Self, BadChecksum> {
        use fmt::Write as _;
        let mut hex = String::with_capacity(digest.len() * 2);
        for b in digest {
            let _ = write!(hex, "{b:02x}");
        }
        Self::new(algo, &hex)
    }

    pub fn matches(&self, digest: &[u8]) -> bool {
        Self::from_bytes(self.algo, digest).is_ok_and(|c| c == *self)
    }
}

impl FromStr for Checksum {
    type Err = BadChecksum;

    /// `sha256:abc…`, `sha256=abc…` or a bare digest whose length names the algorithm.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        if let Some((algo, hex)) = s.split_once([':', '=']) {
            return Self::new(HashAlgo::from_name(algo).ok_or(BadChecksum)?, hex);
        }
        let algo = HashAlgo::ALL.into_iter().find(|a| a.digest_len() * 2 == s.len()).ok_or(BadChecksum)?;
        Self::new(algo, s)
    }
}

impl fmt::Display for Checksum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.algo.name(), self.hex)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_forms() {
        let sha = "a".repeat(64);
        let c: Checksum = format!("SHA-256:{}", sha.to_uppercase()).parse().unwrap();
        assert_eq!(c, Checksum { algo: HashAlgo::Sha256, hex: sha.clone() });
        assert_eq!(c.to_string().parse::<Checksum>().unwrap(), c);
        assert_eq!(sha.parse::<Checksum>().unwrap().algo, HashAlgo::Sha256);
        assert_eq!("0".repeat(32).parse::<Checksum>().unwrap().algo, HashAlgo::Md5);
        assert!("sha256:abc".parse::<Checksum>().is_err());
        assert!("crc32:00000000".parse::<Checksum>().is_err());
        assert!("zz".repeat(20).parse::<Checksum>().is_err());
    }

    #[test]
    fn matches_bytes() {
        let c = Checksum::from_bytes(HashAlgo::Md5, &[0xab; 16]).unwrap();
        assert!(c.matches(&[0xab; 16]));
        assert!(!c.matches(&[0xac; 16]));
    }
}
