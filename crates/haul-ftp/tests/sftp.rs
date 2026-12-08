#![allow(clippy::unwrap_used, clippy::expect_used, clippy::unused_async_trait_impl)]

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use haul_engine::{Connection as _, Download, Options, Source as _, SourceError, Span, Target, part_path};
use haul_ftp::{SftpConfig, SftpSource, TrustPolicy};
use haul_testkit::pattern;
use haul_types::{ByteRange, Credentials, Tunnel, TunnelKind};
use russh::{
    Channel, ChannelId,
    keys::{
        PrivateKey, PublicKey,
        ssh_key::{LineEnding, private::Ed25519Keypair},
    },
    server::{Auth, ChannelOpenHandle, Msg, Server as _, Session, VerifiedPublicKey},
};
use russh_sftp::protocol::{Attrs, Data, FileAttributes, Handle, OpenFlags, Status, StatusCode, Version};
use tokio::net::TcpListener;

const MIB: u64 = 1 << 20;
/// Reads are capped below the client's request size, exercising its short-read handling.
const SERVER_READ_CAP: usize = 20_000;
const MTIME: u32 = 1_700_000_000;

fn key(seed: u8) -> PrivateKey {
    PrivateKey::from(Ed25519Keypair::from_seed(&[seed; 32]))
}

type Files = Arc<HashMap<String, Arc<Vec<u8>>>>;

#[derive(Clone)]
struct Server {
    files: Files,
    password: (&'static str, &'static str),
    client_key: PublicKey,
}

struct Ssh {
    server: Server,
    channels: HashMap<ChannelId, Channel<Msg>>,
}

impl russh::server::Server for Server {
    type Handler = Ssh;

    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Ssh {
        Ssh { server: self.clone(), channels: HashMap::new() }
    }
}

impl russh::server::Handler for Ssh {
    type Error = russh::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        Ok(if (user, password) == self.server.password { Auth::Accept } else { Auth::reject() })
    }

    async fn auth_publickey(&mut self, _user: &str, key: VerifiedPublicKey<'_>) -> Result<Auth, Self::Error> {
        Ok(if *key.public_key == self.server.client_key { Auth::Accept } else { Auth::reject() })
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        id: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        match self.channels.remove(&id) {
            Some(channel) if name == "sftp" => {
                session.channel_success(id)?;
                russh_sftp::server::run(channel.into_stream(), Sftp(Arc::clone(&self.server.files))).await;
            }
            _ => session.channel_failure(id)?,
        }
        Ok(())
    }
}

struct Sftp(Files);

impl Sftp {
    fn file(&self, path: &str) -> Result<&Arc<Vec<u8>>, StatusCode> {
        self.0.get(path).ok_or(StatusCode::NoSuchFile)
    }
}

impl russh_sftp::server::Handler for Sftp {
    type Error = StatusCode;

    fn unimplemented(&self) -> StatusCode {
        StatusCode::OpUnsupported
    }

    async fn init(&mut self, _: u32, _: HashMap<String, String>) -> Result<Version, StatusCode> {
        Ok(Version::new())
    }

    async fn open(
        &mut self,
        id: u32,
        path: String,
        _: OpenFlags,
        _: FileAttributes,
    ) -> Result<Handle, StatusCode> {
        self.file(&path)?;
        Ok(Handle { id, handle: path })
    }

    async fn close(&mut self, id: u32, _: String) -> Result<Status, StatusCode> {
        Ok(Status { id, status_code: StatusCode::Ok, error_message: "Ok".into(), language_tag: "en".into() })
    }

    async fn read(&mut self, id: u32, handle: String, offset: u64, len: u32) -> Result<Data, StatusCode> {
        let file = self.file(&handle)?;
        let start = usize::try_from(offset).unwrap();
        if start >= file.len() {
            return Err(StatusCode::Eof);
        }
        let end = file.len().min(start + (len as usize).min(SERVER_READ_CAP));
        Ok(Data { id, data: file[start..end].to_vec() })
    }

    async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, StatusCode> {
        let file = self.file(&path)?;
        let attrs =
            FileAttributes { size: Some(file.len() as u64), mtime: Some(MTIME), ..FileAttributes::empty() };
        Ok(Attrs { id, attrs })
    }
}

struct Fixture {
    port: u16,
    host_key: PublicKey,
    dir: tempfile::TempDir,
}

impl Fixture {
    async fn start(size: u64) -> Self {
        let mut data = vec![0; usize::try_from(size).unwrap()];
        pattern::fill(0, &mut data);
        let files = Arc::new(HashMap::from([("/file.bin".to_owned(), Arc::new(data))]));
        let host = key(1);
        let host_key = host.public_key().clone();
        let config = russh::server::Config {
            keys: vec![host],
            auth_rejection_time: Duration::ZERO,
            auth_rejection_time_initial: Some(Duration::ZERO),
            ..russh::server::Config::default()
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut server =
            Server { files, password: ("bob", "hunter2"), client_key: key(2).public_key().clone() };
        tokio::spawn(async move { server.run_on_socket(Arc::new(config), &listener).await });
        Self { port, host_key, dir: tempfile::tempdir().unwrap() }
    }

    fn url(&self, path: &str) -> String {
        format!("sftp://127.0.0.1:{}{path}", self.port)
    }

    /// A `known_hosts` file listing `key` for the server.
    fn known_hosts(&self, key: &PublicKey) -> PathBuf {
        let path = self.dir.path().join(format!("known_hosts_{}", rand_suffix(key)));
        let line = format!("# comment\n[127.0.0.1]:{} {}\n", self.port, key.to_openssh().unwrap());
        std::fs::write(&path, line).unwrap();
        path
    }

    fn config(&self) -> SftpConfig {
        SftpConfig {
            credentials: Some(Credentials::new("bob", "hunter2")),
            key_files: Vec::new(),
            known_hosts: vec![self.known_hosts(&self.host_key)],
            trust: TrustPolicy::Strict,
            connect_timeout: Duration::from_secs(60),
            key_passphrase: None,
            proxy: None,
        }
    }
}

fn rand_suffix(key: &PublicKey) -> String {
    key.fingerprint(russh::keys::HashAlg::Sha256)
        .to_string()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(8)
        .collect()
}

async fn read_all<B: haul_engine::Body>(body: &mut B) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(chunk) = body.chunk().await.unwrap() {
        out.extend_from_slice(&chunk);
    }
    out
}

fn protocol_error(r: Result<impl Sized, SourceError>) -> String {
    match r {
        Err(SourceError::Protocol(m)) => m,
        Err(e) => panic!("unexpected error {e:?}"),
        Ok(_) => panic!("expected an error"),
    }
}

#[tokio::test]
async fn password_auth_whole_and_ranges() {
    let fx = Fixture::start(MIB + 3).await;
    let source = SftpSource::new(&fx.url("/file.bin"), fx.config()).unwrap();
    let (probe, mut conn) = source.probe().await.unwrap();
    assert_eq!(probe.size, Some(MIB + 3));
    assert!(probe.ranges);
    assert_eq!(probe.validator, Some(haul_engine::Validator::LastModified(MTIME.to_string())));
    assert_eq!(probe.filename.as_deref(), Some("file.bin"));
    assert_eq!(conn.protocol(), Some("SFTP"));

    let data = read_all(&mut conn.fetch(Span::Whole, probe.validator.as_ref()).await.unwrap()).await;
    assert_eq!(data.len() as u64, MIB + 3);
    assert_eq!(pattern::first_mismatch(0, &data), None);
    for (start, end) in [(10, 100_000), (500_000, MIB + 3)] {
        let span = Span::Range(ByteRange::new(start, end).unwrap());
        let data = read_all(&mut conn.fetch(span, None).await.unwrap()).await;
        assert_eq!(data.len() as u64, end - start);
        assert_eq!(pattern::first_mismatch(start, &data), None);
    }
    let changed = haul_engine::Validator::LastModified("1".into());
    let mut fresh = source.connect().await.unwrap();
    assert!(matches!(fresh.fetch(Span::Whole, Some(&changed)).await, Err(SourceError::Changed)));
}

#[tokio::test]
async fn auth_failures_are_401_and_missing_files_404() {
    let fx = Fixture::start(1000).await;
    let wrong = SftpConfig { credentials: Some(Credentials::new("bob", "nope")), ..fx.config() };
    let source = SftpSource::new(&fx.url("/file.bin"), wrong).unwrap();
    assert!(matches!(source.probe().await, Err(SourceError::Status(401))));
    // The URL's userinfo wins over the configured credentials.
    let source = SftpSource::new(
        &fx.url("/file.bin").replace("sftp://", "sftp://bob:hunter2@"),
        SftpConfig { credentials: Some(Credentials::new("bob", "nope")), ..fx.config() },
    )
    .unwrap();
    assert!(source.probe().await.is_ok());

    let missing = SftpSource::new(&fx.url("/nope.bin"), fx.config()).unwrap();
    assert!(matches!(missing.probe().await, Err(SourceError::Status(404))));
}

#[tokio::test]
async fn key_file_auth() {
    let fx = Fixture::start(1000).await;
    let write_key = |seed: u8| {
        let path = fx.dir.path().join(format!("id_{seed}"));
        std::fs::write(&path, key(seed).to_openssh(LineEnding::LF).unwrap().as_bytes()).unwrap();
        path
    };
    let (good, bad) = (write_key(2), write_key(3));
    let cfg = |keys: Vec<PathBuf>| SftpConfig { credentials: None, key_files: keys, ..fx.config() };
    let url = fx.url("/file.bin").replace("sftp://", "sftp://bob@");
    let rejected = SftpSource::new(&url, cfg(vec![bad.clone()])).unwrap();
    assert!(matches!(rejected.probe().await, Err(SourceError::Status(401))));
    let accepted = SftpSource::new(&url, cfg(vec![bad, fx.dir.path().join("absent"), good])).unwrap();
    let (probe, _) = accepted.probe().await.unwrap();
    assert_eq!(probe.size, Some(1000));
}

#[tokio::test]
async fn encrypted_key_needs_its_passphrase() {
    use russh::keys::ssh_key::{Cipher, Kdf};
    let fx = Fixture::start(1000).await;
    let kdf = Kdf::Bcrypt { salt: vec![7; 16], rounds: 4 };
    let locked = key(2).encrypt_with(Cipher::Aes256Ctr, kdf, 42, "open sesame").unwrap();
    let path = fx.dir.path().join("id_locked");
    std::fs::write(&path, locked.to_openssh(LineEnding::LF).unwrap().as_bytes()).unwrap();
    let url = fx.url("/file.bin").replace("sftp://", "sftp://bob@");
    let cfg = |passphrase: Option<&str>| SftpConfig {
        credentials: None,
        key_files: vec![path.clone()],
        key_passphrase: passphrase.map(str::to_owned),
        ..fx.config()
    };
    for wrong in [None, Some("nope")] {
        let source = SftpSource::new(&url, cfg(wrong)).unwrap();
        assert!(matches!(source.probe().await, Err(SourceError::Passphrase)), "{wrong:?}");
    }
    let (probe, _) = SftpSource::new(&url, cfg(Some("open sesame"))).unwrap().probe().await.unwrap();
    assert_eq!(probe.size, Some(1000));
}

#[tokio::test]
async fn through_a_socks5_proxy() {
    let fx = Fixture::start(1000).await;
    let proxy = haul_testkit::Proxy::socks5(Some(("u", "p"))).await.unwrap();
    let tunnel = Tunnel {
        kind: TunnelKind::Socks5 { remote_dns: true },
        host: "127.0.0.1".into(),
        port: proxy.addr().port(),
        login: Some(Credentials::new("u", "p")),
    };
    let cfg = SftpConfig { proxy: Some(tunnel), ..fx.config() };
    let (probe, _) = SftpSource::new(&fx.url("/file.bin"), cfg).unwrap().probe().await.unwrap();
    assert_eq!(probe.size, Some(1000));
    let stats = proxy.stats();
    assert_eq!(stats.tunnels, 1, "{stats:?}");
    assert_eq!(stats.targets, [format!("127.0.0.1:{}", fx.port)]);
}

#[tokio::test]
async fn known_hosts_policy() {
    let fx = Fixture::start(1000).await;
    let url = fx.url("/file.bin");

    let unknown = SftpConfig { known_hosts: Vec::new(), ..fx.config() };
    let err = protocol_error(SftpSource::new(&url, unknown).unwrap().probe().await);
    assert!(err.contains("not a known host"), "{err}");

    let learned: PathBuf = fx.dir.path().join("learned").join("known_hosts");
    let accept =
        SftpConfig { known_hosts: Vec::new(), trust: TrustPolicy::AcceptNew(learned.clone()), ..fx.config() };
    SftpSource::new(&url, accept.clone()).unwrap().probe().await.unwrap();
    SftpSource::new(&url, accept).unwrap().probe().await.unwrap();
    let recorded = std::fs::read_to_string(&learned).unwrap();
    assert_eq!(recorded.lines().filter(|l| !l.is_empty()).count(), 1, "{recorded}");
    let strict = SftpConfig { known_hosts: vec![learned.clone()], ..fx.config() };
    SftpSource::new(&url, strict).unwrap().probe().await.unwrap();

    // A different key on record is refused even when new hosts would be accepted.
    let impostor = fx.known_hosts(key(9).public_key());
    let changed =
        SftpConfig { known_hosts: vec![impostor], trust: TrustPolicy::AcceptNew(learned), ..fx.config() };
    let err = protocol_error(SftpSource::new(&url, changed).unwrap().probe().await);
    assert!(err.contains("changed"), "{err}");
}

#[tokio::test]
async fn ranged_download_over_several_sessions() {
    let fx = Fixture::start(12 * MIB).await;
    let source = Arc::new(SftpSource::new(&fx.url("/file.bin"), fx.config()).unwrap());
    let out_dir = tempfile::tempdir().unwrap();
    let mut options = Options {
        seed_connections: 4,
        max_connections: 4,
        adaptive: false,
        stall_timeout: Duration::from_secs(60),
        ..Options::default()
    };
    options.policy.min_split = 256 << 10;
    let out = Download::new(source, Target::Directory(out_dir.path().to_owned()))
        .options(options)
        .run()
        .await
        .unwrap();
    let dest: &Path = &out_dir.path().join("file.bin");
    let data = std::fs::read(dest).unwrap();
    assert_eq!(data.len() as u64, 12 * MIB);
    assert_eq!(pattern::first_mismatch(0, &data), None);
    assert!(!part_path(dest).exists());
    assert!(out.peak_connections >= 2, "peak {}", out.peak_connections);
}
