//! `BitTorrent` and magnet downloads on [librqbit]: one session shared by every torrent,
//! started on first use, with its state (resume data, metadata) under one directory.
//!
//! Torrents are keyed by the link they were added with: a magnet link or a `.torrent` URL.
//! A `.torrent` file is saved with [`Torrents::save_file`], which returns a magnet link to use.

#![forbid(unsafe_code)]

mod index;
mod link;
mod status;
#[cfg(feature = "testing")]
pub mod testing;

use std::{
    fmt, fs,
    net::{Ipv6Addr, SocketAddr},
    num::NonZeroU32,
    path::{Component, Path, PathBuf},
    str::FromStr,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use anyhow::Context;
pub use anyhow::{Error, Result};
use haul_types::Rate;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, ListenerOptions, ManagedTorrent, Session,
    SessionOptions, SessionPersistenceConfig, TorrentStatsState, api::TorrentIdOrHash, dht::Id20,
    limits::LimitsConfig, torrent_from_bytes,
};
use tokio::sync::OnceCell;

use crate::index::{Entry, Index};
pub use crate::{
    link::{is_torrent_link, magnet_info_hash, magnet_name},
    status::{FileStatus, Phase, Status},
};

/// How the session finds peers. Defaults suit a desktop client.
#[derive(Debug, Clone)]
#[expect(clippy::struct_excessive_bools, reason = "independent switches")]
pub struct Config {
    /// Resume data, metadata and the DHT's routing table live here.
    pub dir: PathBuf,
    /// TCP port for incoming peers; 0 picks one, `None` doesn't listen.
    pub listen_port: Option<u16>,
    pub dht: bool,
    pub trackers: bool,
    /// Multicast discovery of peers on the local network.
    pub local_discovery: bool,
    /// Ask the router to forward the listening port.
    pub upnp: bool,
    /// Trackers asked about every torrent, besides its own.
    pub extra_trackers: Vec<String>,
}

impl Config {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            listen_port: Some(0),
            dht: true,
            trackers: true,
            local_discovery: true,
            upnp: true,
            extra_trackers: Vec::new(),
        }
    }

    /// Talks only to `extra_trackers` and the peers they name: no DHT, multicast or `UPnP`.
    pub fn isolated(dir: impl Into<PathBuf>) -> Self {
        Self { dht: false, local_discovery: false, upnp: false, ..Self::new(dir) }
    }
}

/// The torrent session. Cheap to clone; clones share it.
#[derive(Clone)]
pub struct Torrents {
    inner: Arc<Inner>,
}

struct Inner {
    config: Config,
    session: OnceCell<Arc<Session>>,
    index: Mutex<Index>,
    /// Download and upload limits, kept for a session that hasn't started yet.
    limits: Mutex<LimitsConfig>,
}

impl fmt::Debug for Torrents {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Torrents")
            .field("dir", &self.inner.config.dir)
            .field("started", &self.inner.session.initialized())
            .finish_non_exhaustive()
    }
}

/// A torrent in the session.
#[derive(Clone)]
pub struct Torrent {
    handle: Arc<ManagedTorrent>,
}

impl fmt::Debug for Torrent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Torrent").field("info_hash", &self.handle.info_hash()).finish_non_exhaustive()
    }
}

impl Torrent {
    pub fn status(&self) -> Status {
        Status::of(&self.handle)
    }

    /// Reads file `index` while it downloads: the pieces under the read position come first,
    /// and reads wait for them.
    pub async fn stream(
        &self,
        index: usize,
    ) -> Result<impl tokio::io::AsyncRead + tokio::io::AsyncSeek + Send + Unpin + use<>> {
        Arc::clone(&self.handle).stream(index).await
    }
}

impl Torrents {
    /// Nothing starts until a torrent does.
    pub fn new(config: Config) -> Self {
        let index = Index::load(config.dir.join("index.json"));
        Self {
            inner: Arc::new(Inner {
                config,
                session: OnceCell::new(),
                index: Mutex::new(index),
                limits: Mutex::new(LimitsConfig::default()),
            }),
        }
    }

    /// Keeps a `.torrent` file's contents for later and returns the magnet link that names it.
    pub fn save_file(&self, bytes: &[u8]) -> Result<String> {
        let meta = torrent_from_bytes(bytes).context(Permanent::NOT_A_TORRENT)?;
        let info = meta.info.data.validate().context(Permanent::NOT_A_TORRENT)?;
        let name = info.name().map(std::borrow::Cow::into_owned);
        self.save_bytes(meta.info_hash, bytes)?;
        Ok(link::magnet(meta.info_hash, name.as_deref()))
    }

    /// Treats files already in `dir` as this torrent's, e.g. to seed what's there. `link` must be
    /// from [`save_file`](Self::save_file).
    pub fn adopt(&self, link: &str, dir: &Path) -> Result<()> {
        let hash = link::magnet_info_hash(link).context(Permanent("not a magnet link"))?;
        let bytes = self.saved_bytes(&hash).context(Permanent("unknown torrent; save its file first"))?;
        let meta = torrent_from_bytes(&bytes).context(Permanent::NOT_A_TORRENT)?;
        let info = meta.info.data.validate().context(Permanent::NOT_A_TORRENT)?;
        let multi = info.iter_file_details().nth(1).is_some();
        let folder = folder(dir, info.name().as_deref(), multi)?;
        self.index().insert(link, Entry { hash, folder, created: true });
        Ok(())
    }

    /// The index of known torrents couldn't be read at the start (it was kept aside): one
    /// not [`known`](Self::knows) may still be in the session, so don't act on its absence.
    pub fn index_damaged(&self) -> bool {
        self.index().damaged()
    }

    /// Already known, so starting it needs no metadata lookup and no network for that.
    pub fn knows(&self, link: &str) -> bool {
        self.index().get(link).is_some()
    }

    /// Starts (or resumes) downloading `link` into `dir`. For a magnet link this waits until
    /// peers have sent the metadata; drop the future to give up.
    pub async fn start(&self, link: &str, dir: &Path) -> Result<Torrent> {
        let session = self.session().await?;
        let entry = self.index().get(link).cloned();
        let known = entry.as_ref().map(|e| e.hash.clone()).or_else(|| link::magnet_info_hash(link));
        if let Some(handle) = known.as_deref().and_then(|h| find(session, h)) {
            // Unpausing while it checks its files would be undone when the check ends.
            let _ = handle.wait_until_initialized().await;
            // Starting a failed torrent checks its files again and carries on.
            if handle.is_paused() || matches!(handle.stats().state, TorrentStatsState::Error) {
                unpause(session, &handle).await?;
            }
            return Ok(Torrent { handle });
        }

        let saved = known.as_deref().and_then(|h| self.saved_bytes(h));
        let (bytes, peers) = match saved {
            Some(bytes) => (bytes, Vec::new()),
            None => resolve(session, link).await?,
        };
        let meta = torrent_from_bytes(&bytes).context(Permanent::NOT_A_TORRENT)?;
        let hash = meta.info_hash;
        let info = meta.info.data.validate().context(Permanent::NOT_A_TORRENT)?;
        let multi = info.iter_file_details().nth(1).is_some();
        let name = info.name().map(std::borrow::Cow::into_owned);
        self.save_bytes(hash, &bytes)?;

        let entry = match entry {
            Some(entry) if entry.hash == hash.as_string() => entry,
            _ => {
                Entry { hash: hash.as_string(), folder: folder(dir, name.as_deref(), multi)?, created: false }
            }
        };
        let options = AddTorrentOptions {
            overwrite: entry.created,
            output_folder: Some(
                entry.folder.to_str().context(Permanent("folder name isn't valid UTF-8"))?.to_owned(),
            ),
            initial_peers: (!peers.is_empty()).then_some(peers),
            ..AddTorrentOptions::default()
        };
        let added = session.add_torrent(AddTorrent::from_bytes(bytes), Some(options)).await;
        let handle = match added {
            Ok(response) => response.into_handle().context("torrent wasn't added")?,
            Err(e) if !entry.created && format!("{e:#}").contains("allow_overwrite") => {
                return Err(Permanent::error(format!(
                    "a file of this torrent already exists in {}",
                    entry.folder.display()
                )));
            }
            Err(e) => return Err(e),
        };
        self.index().insert(link, Entry { created: true, ..entry });
        if handle.is_paused() {
            unpause(session, &handle).await?;
        }
        Ok(Torrent { handle })
    }

    /// The torrent for `link`, if it's in the session.
    pub async fn get(&self, link: &str) -> Option<Torrent> {
        let hash = self.hash(link)?;
        let session = self.session().await.ok()?;
        find(session, &hash).map(|handle| Torrent { handle })
    }

    /// Stops transferring; [`start`](Self::start) carries on from here.
    pub async fn pause(&self, torrent: &Torrent) -> Result<()> {
        let session = self.session().await?;
        if !torrent.handle.is_paused() {
            session.pause(&torrent.handle).await?;
        }
        Ok(())
    }

    /// Takes `link` out of the session, keeping its files. Starting it again checks them.
    pub async fn forget(&self, link: &str) -> Result<()> {
        self.drop_link(link, false).await
    }

    /// Takes `link` out of the session and deletes what it downloaded.
    pub async fn remove(&self, link: &str) -> Result<()> {
        self.drop_link(link, true).await
    }

    async fn drop_link(&self, link: &str, delete_files: bool) -> Result<()> {
        let Some(hash) = self.hash(link) else { return Ok(()) };
        let entry = self.index().remove(link);
        if self.index().shares(&hash) {
            return Ok(());
        }
        let session = if self.inner.session.initialized() || entry.is_some() {
            Some(self.session().await?)
        } else {
            None
        };
        if let Some(session) = session
            && let Ok(id) = Id20::from_str(&hash)
            && find(session, &hash).is_some()
        {
            session.delete(TorrentIdOrHash::Hash(id), delete_files).await?;
        }
        if delete_files {
            let _ = fs::remove_file(self.bytes_path(&hash));
        }
        Ok(())
    }

    /// Download and upload limits for every torrent together; `None` is unlimited.
    pub fn set_limits(&self, down: Option<Rate>, up: Option<Rate>) {
        let limits = LimitsConfig { download_bps: bps(down), upload_bps: bps(up) };
        *self.inner.limits.lock().unwrap_or_else(PoisonError::into_inner) = limits;
        if let Some(session) = self.inner.session.get() {
            apply_limits(session, limits);
        }
    }

    /// Where peers can reach us, once started.
    pub async fn listen_addr(&self) -> Result<Option<SocketAddr>> {
        Ok(self.session().await?.listen_addr())
    }

    /// Pauses everything and closes the session. Resume data is already saved.
    pub async fn shutdown(&self) {
        if let Some(session) = self.inner.session.get() {
            session.stop().await;
        }
    }

    async fn session(&self) -> Result<&Arc<Session>> {
        self.inner.session.get_or_try_init(|| self.open()).await
    }

    async fn open(&self) -> Result<Arc<Session>> {
        let config = &self.inner.config;
        fs::create_dir_all(&config.dir).with_context(|| format!("creating {}", config.dir.display()))?;
        let limits = *self.inner.limits.lock().unwrap_or_else(PoisonError::into_inner);
        let session =
            match Session::new_with_opts(config.dir.clone(), options(config, limits, config.listen_port))
                .await
            {
                // The usual port is taken: any will do.
                Err(e) if config.listen_port.is_some_and(|p| p != 0) => {
                    tracing::warn!(error = %format!("{e:#}"), "torrent port busy; using another");
                    Session::new_with_opts(config.dir.clone(), options(config, limits, Some(0))).await
                }
                other => other,
            }
            .context("starting the BitTorrent session")?;
        // Restored torrents wait for the host to start them, in queue order.
        let restored = session.with_torrents(|all| all.map(|(_, h)| Arc::clone(h)).collect::<Vec<_>>());
        for handle in restored.iter().filter(|h| !h.is_paused()) {
            if let Err(e) = session.pause(handle).await {
                tracing::debug!(error = %format!("{e:#}"), "could not pause a restored torrent");
            }
        }
        Ok(session)
    }

    fn hash(&self, link: &str) -> Option<String> {
        self.index().get(link).map(|e| e.hash.clone()).or_else(|| link::magnet_info_hash(link))
    }

    fn index(&self) -> MutexGuard<'_, Index> {
        self.inner.index.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn bytes_path(&self, hash: &str) -> PathBuf {
        self.inner.config.dir.join("files").join(format!("{hash}.torrent"))
    }

    fn saved_bytes(&self, hash: &str) -> Option<Vec<u8>> {
        fs::read(self.bytes_path(hash)).ok()
    }

    fn save_bytes(&self, hash: Id20, bytes: &[u8]) -> Result<()> {
        let path = self.bytes_path(&hash.as_string());
        if path.exists() {
            return Ok(());
        }
        let dir = path.parent().context("no parent")?;
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, bytes).and_then(|()| fs::rename(&tmp, &path)).context("saving the .torrent file")
    }
}

/// A `.torrent` file describing `path` (a file or a folder), announcing to `trackers`.
pub async fn make_torrent(path: &Path, trackers: Vec<String>) -> Result<Vec<u8>> {
    let size = total_size(path).with_context(|| format!("reading {}", path.display()))?;
    let options =
        librqbit::CreateTorrentOptions { name: None, trackers, piece_length: Some(piece_length(size)) };
    let spawner = librqbit::spawn_utils::BlockingSpawner::new(1);
    let torrent = librqbit::create_torrent(path, options, &spawner).await?;
    Ok(torrent.as_bytes()?.to_vec())
}

/// About a thousand pieces, as a power of two from 256 KiB to 16 MiB. librqbit's own choice is
/// always 2 MiB, which leaves a small torrent one piece: no progress shows until it's all here.
fn piece_length(size: u64) -> u32 {
    let wanted = (size / 1024).next_power_of_two().clamp(256 << 10, 16 << 20);
    u32::try_from(wanted).unwrap_or(16 << 20)
}

fn total_size(path: &Path) -> std::io::Result<u64> {
    let meta = fs::metadata(path)?;
    if !meta.is_dir() {
        return Ok(meta.len());
    }
    fs::read_dir(path)?.map(|entry| total_size(&entry?.path())).sum()
}

fn options(config: &Config, ratelimits: LimitsConfig, port: Option<u16>) -> SessionOptions {
    use librqbit::{DhtSessionConfig, dht::DhtPersistenceConfig};
    SessionOptions {
        dht: config.dht.then(|| DhtSessionConfig {
            bootstrap_addrs: None,
            port: None,
            persistence: Some(DhtPersistenceConfig {
                dump_interval: None,
                config_filename: Some(config.dir.join("dht.json")),
            }),
        }),
        disable_trackers: !config.trackers,
        fastresume: true,
        persistence: Some(SessionPersistenceConfig::Json { folder: Some(config.dir.join("session")) }),
        listen: port.map(|port| ListenerOptions {
            listen_addr: (Ipv6Addr::UNSPECIFIED, port).into(),
            enable_upnp_port_forwarding: config.upnp,
            ..ListenerOptions::default()
        }),
        ratelimits,
        trackers: config.extra_trackers.iter().filter_map(|t| t.parse().ok()).collect(),
        disable_local_service_discovery: !config.local_discovery,
        ..SessionOptions::default()
    }
}

/// Fetches a magnet link's metadata from peers, or a `.torrent` URL; also returns the peers
/// seen while doing so, to start from.
async fn resolve(session: &Arc<Session>, link: &str) -> Result<(Vec<u8>, Vec<SocketAddr>)> {
    let options = AddTorrentOptions { list_only: true, ..AddTorrentOptions::default() };
    match session.add_torrent(AddTorrent::from_url(link.trim()), Some(options)).await? {
        AddTorrentResponse::ListOnly(listed) => Ok((listed.torrent_bytes.to_vec(), listed.seen_peers)),
        AddTorrentResponse::AlreadyManaged(_, handle) | AddTorrentResponse::Added(_, handle) => {
            let bytes = handle.with_metadata(|m| m.torrent_bytes.to_vec())?;
            Ok((bytes, Vec::new()))
        }
    }
}

/// Starts a paused (or failed) torrent. One the session restored can go live by itself between
/// the check and this ("torrent is already live"): that's started too, not a failure.
async fn unpause(session: &Arc<Session>, handle: &Arc<ManagedTorrent>) -> Result<()> {
    match session.unpause(handle).await {
        Err(_) if matches!(handle.stats().state, TorrentStatsState::Live) => Ok(()),
        other => other,
    }
}

/// An error that trying again won't fix: a broken `.torrent`, a name Haul won't use, files of
/// another torrent in the way. Shown in the same words as before.
#[derive(Debug)]
struct Permanent<S = String>(S);

impl Permanent<&'static str> {
    const NOT_A_TORRENT: Self = Self("not a valid .torrent file");
}

impl Permanent {
    fn error(words: String) -> Error {
        Error::new(Self(words))
    }
}

impl<S: fmt::Display> fmt::Display for Permanent<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl<S: fmt::Debug + fmt::Display> std::error::Error for Permanent<S> {}

/// Whether trying `e` again can't help. Anything else (the session can't open, a busy disk,
/// the network) may well pass.
pub fn is_permanent(e: &Error) -> bool {
    use std::io::ErrorKind;
    e.downcast_ref::<Permanent>().is_some()
        || e.downcast_ref::<Permanent<&'static str>>().is_some()
        || e.chain().any(|cause| {
            cause.is::<Permanent>()
                || cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
                    matches!(
                        io.kind(),
                        ErrorKind::InvalidData | ErrorKind::InvalidInput | ErrorKind::Unsupported
                    )
                })
        })
}

fn find(session: &Session, hash: &str) -> Option<Arc<ManagedTorrent>> {
    session.get(TorrentIdOrHash::Hash(Id20::from_str(hash).ok()?))
}

/// A multi-file torrent gets a folder named after it; a single file goes straight into `dir`.
fn folder(dir: &Path, name: Option<&str>, multi: bool) -> Result<PathBuf> {
    if !multi {
        return Ok(dir.to_owned());
    }
    let name = name.filter(|n| !n.is_empty()).unwrap_or("torrent");
    let mut parts = Path::new(name).components();
    match (parts.next(), parts.next()) {
        (Some(Component::Normal(_)), None) => Ok(dir.join(name)),
        _ => Err(Permanent::error(format!("torrent name {name:?} isn't a plain folder name"))),
    }
}

fn bps(rate: Option<Rate>) -> Option<NonZeroU32> {
    rate.and_then(|r| NonZeroU32::new(u32::try_from(r.0).unwrap_or(u32::MAX)))
}

fn apply_limits(session: &Session, limits: LimitsConfig) {
    if session.ratelimits.get_download_bps() != limits.download_bps {
        session.ratelimits.set_download_bps(limits.download_bps);
    }
    if session.ratelimits.get_upload_bps() != limits.upload_bps {
        session.ratelimits.set_upload_bps(limits.upload_bps);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn piece_lengths() {
        assert_eq!(piece_length(0), 256 << 10);
        assert_eq!(piece_length(2 << 20), 256 << 10);
        assert_eq!(piece_length(1 << 30), 1 << 20);
        assert_eq!(piece_length(1 << 40), 16 << 20);
    }

    #[test]
    fn folders() {
        let dir = Path::new("/d");
        assert_eq!(folder(dir, Some("a.iso"), false).unwrap(), dir);
        assert_eq!(folder(dir, Some("Album"), true).unwrap(), dir.join("Album"));
        assert_eq!(folder(dir, None, true).unwrap(), dir.join("torrent"));
        assert!(folder(dir, Some("../up"), true).is_err());
        assert!(folder(dir, Some("a/b"), true).is_err());
    }

    #[test]
    fn limits_saturate() {
        assert_eq!(bps(None), None);
        assert_eq!(bps(Some(Rate(0))), None);
        assert_eq!(bps(Some(Rate(u64::MAX))), NonZeroU32::new(u32::MAX));
    }

    /// Broken files and names Haul won't use aren't tried again, in the same words as before;
    /// a session that can't open (here: its folder is a file) is.
    #[tokio::test]
    async fn which_errors_are_permanent() {
        let dir = tempfile::tempdir().unwrap();
        let torrents = Torrents::new(Config::isolated(dir.path().join("state")));
        let broken = torrents.save_file(b"not bencode").unwrap_err();
        assert!(is_permanent(&broken));
        assert!(format!("{broken:#}").starts_with("not a valid .torrent file: "), "{broken:#}");
        let name = folder(dir.path(), Some("../up"), true).unwrap_err();
        assert!(is_permanent(&name));
        assert_eq!(name.to_string(), r#"torrent name "../up" isn't a plain folder name"#);
        assert!(is_permanent(&torrents.adopt("http://x/a.torrent", dir.path()).unwrap_err()));
        assert!(is_permanent(
            &Error::new(std::io::Error::from(std::io::ErrorKind::InvalidData)).context("x")
        ));

        let blocked = dir.path().join("file");
        fs::write(&blocked, b"").unwrap();
        let session = Torrents::new(Config { listen_port: None, ..Config::isolated(blocked.join("state")) });
        let magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";
        let cant_open = session.start(magnet, dir.path()).await.unwrap_err();
        assert!(!is_permanent(&cant_open), "{cant_open:#}");
        assert!(!is_permanent(&anyhow::anyhow!("connection reset by peer")));
    }
}
