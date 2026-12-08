//! LAN sharing between Haul instances, off unless the user turns it on. Instances find each other
//! with mDNS and pair once with a 6-digit code, which pins each other's certificate. Before a
//! download, the host asks paired peers whether they have the file (matched by hash, or by URL,
//! size and validator); a peer that does becomes one more mirror, which the engine verifies
//! against the origin like any other.

#![forbid(unsafe_code)]

mod catalog;
mod discovery;
mod identity;
mod pairing;
mod peers;
mod proto;
mod server;
mod source;
mod tls;

use std::{
    io,
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use haul_engine::DynSource;
use tokio::{net::TcpListener, task::JoinHandle};

pub use crate::{
    catalog::{Catalog, Offer, Query, ShareId, Shared, normalise_url},
    discovery::Found,
    identity::{BadFingerprint, Fingerprint, Identity},
    peers::Peer,
    proto::Refusal,
    source::{PeerBody, PeerConn, PeerSource},
};
use crate::{
    discovery::{Discovery, Seen},
    pairing::{Role, Window},
    peers::Peers,
    proto::{Request, Response, receive, send},
};

/// How long a peer gets to say whether it has a file.
const ASK_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub struct Config {
    /// Shown to other instances, e.g. the computer's name.
    pub name: String,
    /// Holds the certificate and the paired peers.
    pub state_dir: PathBuf,
    pub bind: SocketAddr,
    /// Announce this instance and look for others with mDNS.
    pub discovery: bool,
}

impl Config {
    pub fn new(name: impl Into<String>, state_dir: impl Into<PathBuf>) -> Self {
        Self {
            name: name.into(),
            state_dir: state_dir.into(),
            bind: SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
            discovery: true,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("TLS: {0}")]
    Tls(#[from] rustls::Error),
    #[error("mDNS: {0}")]
    Discovery(#[from] mdns_sd::Error),
    #[error("{0}")]
    Refused(#[from] Refusal),
    #[error("the other instance couldn't prove it knows the code")]
    Impostor,
    #[error("no address known for this peer")]
    NoAddress,
    #[error("unexpected reply from the peer")]
    Protocol,
    #[error("the peer didn't answer in time")]
    Timeout,
}

/// A running LAN service: shares the [`Catalog`] with paired peers and finds their copies.
#[derive(Debug)]
pub struct Node {
    inner: Arc<Inner>,
    addr: SocketAddr,
    server: JoinHandle<()>,
    _discovery: Option<Discovery>,
}

#[derive(Debug)]
pub(crate) struct Inner {
    name: String,
    identity: Identity,
    fingerprint: Fingerprint,
    peers: Mutex<Peers>,
    catalog: Catalog,
    pairing: Mutex<Option<Window>>,
    seen: Seen,
    /// Bytes sent to peers.
    served: AtomicU64,
}

impl Drop for Node {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Node {
    pub async fn start(config: Config, catalog: Catalog) -> Result<Self, Error> {
        let identity = Identity::load_or_create(&config.state_dir)?;
        let fingerprint = identity.fingerprint();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls::server(&identity)?));
        let inner = Arc::new(Inner {
            name: config.name.clone(),
            identity,
            fingerprint,
            peers: Mutex::new(Peers::load(&config.state_dir)?),
            catalog,
            pairing: Mutex::new(None),
            seen: Seen::default(),
            served: AtomicU64::new(0),
        });
        let listener = TcpListener::bind(config.bind).await?;
        let addr = listener.local_addr()?;
        let discovery = if config.discovery {
            Some(Discovery::start(&config.name, fingerprint, addr.port(), Arc::clone(&inner.seen))?)
        } else {
            None
        };
        let server = tokio::spawn(server::run(Arc::clone(&inner), listener, acceptor));
        Ok(Self { inner, addr, server, _discovery: discovery })
    }

    /// Where peers reach this instance (the bound address, port included).
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn fingerprint(&self) -> Fingerprint {
        self.inner.fingerprint
    }

    pub fn catalog(&self) -> &Catalog {
        &self.inner.catalog
    }

    /// Bytes sent to peers since start.
    pub fn served(&self) -> u64 {
        self.inner.served.load(Ordering::Relaxed)
    }

    pub fn peers(&self) -> Vec<Peer> {
        self.inner.peers().list().to_vec()
    }

    /// Instances seen on the network, other than this one.
    pub fn discovered(&self) -> Vec<Found> {
        let mut found: Vec<Found> =
            self.inner.seen.lock().unwrap_or_else(PoisonError::into_inner).values().cloned().collect();
        found.sort_by(|a, b| a.name.cmp(&b.name).then(a.fingerprint.cmp(&b.fingerprint)));
        found
    }

    /// Opens pairing for two minutes and returns the code to show; another instance enters it
    /// in [`Node::pair`]. A few wrong codes close it.
    pub fn start_pairing(&self) -> Result<String, Error> {
        let code = pairing::new_code()?;
        *self.inner.pairing.lock().unwrap_or_else(PoisonError::into_inner) = Some(Window::new(code.clone()));
        Ok(code)
    }

    pub fn stop_pairing(&self) {
        *self.inner.pairing.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Pairs with the instance at `addr` that shows `code`; both then trust each other.
    pub async fn pair(&self, addr: SocketAddr, code: &str) -> Result<Peer, Error> {
        let config = Arc::new(tls::client(&self.inner.identity, None)?);
        let (mut stream, server_fp) = source::connect(&config, addr).await?;
        let (spake, message) = pairing::start(code);
        let request = Request::Pair { name: self.inner.name.clone(), port: self.addr.port(), spake: message };
        send(&mut stream, &request).await?;
        let (name, theirs) = match receive(&mut stream).await? {
            Some(Response::Pair { name, spake }) => (name, spake),
            Some(Response::Error { error }) => return Err(error.into()),
            _ => return Err(Error::Protocol),
        };
        let key = spake.finish(&theirs).map_err(|_| Refusal::WrongCode)?;
        let own = self.inner.fingerprint;
        send(&mut stream, &Request::Confirm { mac: pairing::mac(&key, Role::Client, server_fp, own) })
            .await?;
        match receive(&mut stream).await? {
            Some(Response::Confirmed { mac })
                if pairing::verify(&key, Role::Server, server_fp, own, &mac) => {}
            Some(Response::Confirmed { .. }) => return Err(Error::Impostor),
            Some(Response::Error { error }) => return Err(error.into()),
            _ => return Err(Error::Protocol),
        }
        let peer = Peer { fingerprint: server_fp, name, addr: Some(addr) };
        self.inner.peers().add(peer.clone())?;
        Ok(peer)
    }

    /// Forgets a peer; it can no longer fetch from this instance, nor this one from it.
    pub fn unpair(&self, fingerprint: Fingerprint) -> Result<bool, Error> {
        Ok(self.inner.peers().remove(fingerprint)?)
    }

    /// Asks one paired peer whether it has the file.
    pub async fn ask(&self, peer: &Peer, query: &Query) -> Result<Option<Offer>, Error> {
        Arc::clone(&self.inner).ask(peer.clone(), query.clone()).await.map(|found| found.map(|f| f.1))
    }

    /// Paired peers that have the file, as labelled mirrors for the engine. Asks all of them at
    /// once; peers that don't answer quickly are left out.
    pub async fn sources(&self, query: &Query) -> Vec<(String, DynSource)> {
        let mut asks = tokio::task::JoinSet::new();
        for peer in self.peers() {
            let inner = Arc::clone(&self.inner);
            let query = query.clone();
            asks.spawn(async move {
                let name = peer.name.clone();
                match tokio::time::timeout(ASK_TIMEOUT, inner.ask(peer, query)).await {
                    Ok(Ok(found)) => found.map(|found| (name, found)),
                    Ok(Err(e)) => {
                        tracing::debug!(peer = name, error = %e, "LAN peer can't help");
                        None
                    }
                    Err(_) => None,
                }
            });
        }
        let mut found = Vec::new();
        while let Some(joined) = asks.join_next().await {
            if let Ok(Some((name, ((addr, config), offer)))) = joined {
                let source = PeerSource::new(addr, config, offer, query.url.clone());
                found.push((format!("lan://{name}"), DynSource::new(source)));
            }
        }
        found.sort_by(|a, b| a.0.cmp(&b.0));
        found
    }
}

type Link = (SocketAddr, Arc<rustls::ClientConfig>);

impl Inner {
    fn peers(&self) -> MutexGuard<'_, Peers> {
        self.peers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_paired(&self, fingerprint: Fingerprint) -> bool {
        self.peers().get(fingerprint).is_some()
    }

    /// A discovered address first (the peer may have moved), else the last known one.
    fn addr_of(&self, peer: &Peer) -> Option<SocketAddr> {
        let seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        let discovered = seen.get(&peer.fingerprint).and_then(|f| f.addrs.first().copied());
        drop(seen);
        if let Some(addr) = discovered {
            self.peers().seen(peer.fingerprint, addr);
        }
        discovered.or(peer.addr)
    }

    async fn ask(self: Arc<Self>, peer: Peer, query: Query) -> Result<Option<(Link, Offer)>, Error> {
        let addr = self.addr_of(&peer).ok_or(Error::NoAddress)?;
        let config = Arc::new(tls::client(&self.identity, Some(peer.fingerprint))?);
        let (mut stream, _) = source::connect(&config, addr).await?;
        send(&mut stream, &Request::Have { query }).await?;
        match receive(&mut stream).await? {
            Some(Response::Have { offer }) => Ok(offer.map(|offer| ((addr, config), offer))),
            Some(Response::Error { error }) => Err(error.into()),
            _ => Err(Error::Protocol),
        }
    }
}
