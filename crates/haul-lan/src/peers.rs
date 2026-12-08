use std::{
    fs, io,
    net::SocketAddr,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::identity::Fingerprint;

const FILE: &str = "lan-peers.json";

/// An instance this one paired with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Peer {
    pub fingerprint: Fingerprint,
    /// The name it gave when pairing.
    pub name: String,
    /// Where it was last seen; discovery keeps it current.
    pub addr: Option<SocketAddr>,
}

/// Paired peers, saved in the state directory.
#[derive(Debug)]
pub(crate) struct Peers {
    path: PathBuf,
    list: Vec<Peer>,
}

impl Peers {
    pub(crate) fn load(dir: &Path) -> io::Result<Self> {
        let path = dir.join(FILE);
        let list = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        Ok(Self { path, list })
    }

    pub(crate) fn list(&self) -> &[Peer] {
        &self.list
    }

    pub(crate) fn get(&self, fingerprint: Fingerprint) -> Option<&Peer> {
        self.list.iter().find(|p| p.fingerprint == fingerprint)
    }

    pub(crate) fn add(&mut self, peer: Peer) -> io::Result<()> {
        self.list.retain(|p| p.fingerprint != peer.fingerprint);
        self.list.push(peer);
        self.save()
    }

    pub(crate) fn remove(&mut self, fingerprint: Fingerprint) -> io::Result<bool> {
        let before = self.list.len();
        self.list.retain(|p| p.fingerprint != fingerprint);
        if self.list.len() == before {
            return Ok(false);
        }
        self.save().map(|()| true)
    }

    /// Remembers a new address; saved only when it changed.
    pub(crate) fn seen(&mut self, fingerprint: Fingerprint, addr: SocketAddr) {
        let Some(peer) = self.list.iter_mut().find(|p| p.fingerprint == fingerprint) else { return };
        if peer.addr != Some(addr) {
            peer.addr = Some(addr);
            if let Err(e) = self.save() {
                tracing::debug!(error = %e, "couldn't save LAN peers");
            }
        }
    }

    fn save(&self) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(&self.list)?)?;
        fs::rename(tmp, &self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_across_loads() {
        let dir = tempfile::tempdir().unwrap();
        let mut peers = Peers::load(dir.path()).unwrap();
        let fp = Fingerprint([7; 32]);
        peers.add(Peer { fingerprint: fp, name: "desk".into(), addr: None }).unwrap();
        peers.seen(fp, "192.168.1.5:4000".parse().unwrap());
        let loaded = Peers::load(dir.path()).unwrap();
        assert_eq!(loaded.list(), peers.list());
        assert_eq!(loaded.get(fp).unwrap().addr, Some("192.168.1.5:4000".parse().unwrap()));
        assert!(peers.remove(fp).unwrap());
        assert!(!peers.remove(fp).unwrap());
        assert_eq!(Peers::load(dir.path()).unwrap().list(), []);
    }
}
